//! `omakai sudo`: let Omakai run a few named things as root.
//!
//! Nothing here runs as root by itself. `setup` hands two small files to `sudo`, which
//! asks for the password in this terminal: the helper (`assets/omakai-root`) and the
//! script that installs it with its sudoers rule (`assets/root-setup.sh`).

use crate::commands::say;
use crate::{SudoCmd, Usage};
use anyhow::{Context, Result, anyhow};
use omakai_core::Config;
use omakai_core::config::{ROOT_HELPER, SudoConfig};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

const HELPER: &str = include_str!("../assets/omakai-root");
const SETUP: &str = include_str!("../assets/root-setup.sh");

const WHAT: &str = "install packages (sudo pacman -S), update the system (sudo pacman -Syu) and restart services (sudo systemctl restart)";

pub fn run(action: Option<SudoCmd>) -> Result<()> {
    match action {
        None | Some(SudoCmd::Status) => status(),
        Some(SudoCmd::Setup { full_update, all }) => setup(full_update, all),
        Some(SudoCmd::Remove) => remove(),
    }
}

/// True when sudo runs the helper for this user without asking for a password.
fn rule_works() -> bool {
    Command::new("sudo").args(["-n", "--", ROOT_HELPER, "check"]).output().is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "ok")
}

/// True when sudo runs anything at all for this user without asking for a password.
fn sudo_is_free() -> bool {
    Command::new("sudo").args(["-n", "true"]).output().is_ok_and(|o| o.status.success())
}

fn status() -> Result<()> {
    let sudo = Config::load().map(|c| c.sudo).unwrap_or_default();
    let helper = rule_works();
    // Asked only where the config claims it: `all` in the file says nothing about sudo itself.
    let free = sudo.enabled && sudo.all && helper && sudo_is_free();
    say(&status_text(&sudo, helper, free, &Config::path()));
    Ok(())
}

/// What `omakai sudo` says. `helper` is whether sudo runs the helper without a password,
/// `free` whether it runs anything without one.
fn status_text(sudo: &SudoConfig, helper: bool, free: bool, config: &Path) -> String {
    match (sudo.enabled, helper) {
        (true, true) if sudo.all && free => "Root is on, all of it: Omakai can run any command with sudo, and your user has root without a password. What it refuses outright is still refused. Turn it off with: omakai sudo remove".into(),
        (true, true) if sudo.all => format!("Root is on in config.toml, all of it, but sudo asks for a password for anything except Omakai's helper, so a command with sudo fails. Set it up with: omakai sudo setup --all. Or keep only the three commands: omakai sudo setup, which sets `all = false` in {}", config.display()),
        (true, true) if sudo.full_update => format!("Root is on: Omakai can {WHAT}. The full update is on too: it can run `omarchy update`, and while one runs your user can run anything as root. Turn it all off with: omakai sudo remove"),
        (true, true) => format!("Root is on: Omakai can {WHAT}. Nothing else runs as root. Turn it off with: omakai sudo remove"),
        (true, false) if sudo.all => "Root is on in config.toml, all of it, but sudo does not let Omakai run its helper and asks for a password, so those commands fail. Set it up with: omakai sudo setup --all".into(),
        (true, false) => "Root is on in config.toml, but sudo does not let Omakai run its helper, so those commands fail. Set it up with: omakai sudo setup".into(),
        (false, true) => format!("Root is off in config.toml, but the helper and its sudoers rule are installed. Turn it on with `[sudo]` and `enabled = true` in {}, then: omakai daemon restart. Or remove them with: omakai sudo remove", config.display()),
        (false, false) => format!("Root is off: Omakai runs nothing as root. To let it {WHAT}, run: omakai sudo setup"),
    }
}

/// Write `text` to a private file in a new private directory, for `sudo` to read.
fn private_file(dir: &Path, name: &str, text: &str) -> Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let path = dir.join(name);
    let _ = std::fs::remove_file(&path);
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path).with_context(|| format!("cannot write {}", path.display()))?;
    file.write_all(text.as_bytes())?;
    Ok(path)
}

/// Run the setup script as root. `sudo` asks for the password in this terminal.
fn as_root(args: &[&str]) -> Result<()> {
    let dir = omakai_proto::paths::runtime_dir().join("sudo-setup");
    let script = private_file(&dir, "root-setup.sh", SETUP)?;
    let helper = private_file(&dir, "omakai-root", HELPER)?;
    let mut cmd = Command::new("sudo");
    cmd.arg("--").arg("sh").arg(&script);
    match args {
        // install <user> <helper-file> [full-update]
        ["install", user, more @ ..] => cmd.arg("install").arg(user).arg(&helper).args(more),
        _ => cmd.args(args),
    };
    let status = cmd.status();
    let _ = std::fs::remove_dir_all(&dir);
    match status {
        Ok(s) if s.success() => Ok(()),
        Ok(_) => Err(anyhow!("sudo did not finish the change, so nothing was turned on. Run the command again and give your password when asked")),
        Err(e) => Err(anyhow!("could not start sudo: {e}. Root commands need sudo installed")),
    }
}

/// What `setup` turns on beyond the three commands.
#[derive(Clone, Copy, PartialEq)]
enum More {
    Nothing,
    FullUpdate,
    All,
}

impl More {
    /// The word `root-setup.sh` takes, and the line `config.toml` needs.
    fn word(self) -> Option<&'static str> {
        match self {
            Self::Nothing => None,
            Self::FullUpdate => Some("full-update"),
            Self::All => Some("all"),
        }
    }

    fn key(self) -> Option<&'static str> {
        match self {
            Self::Nothing => None,
            Self::FullUpdate => Some("full_update"),
            Self::All => Some("all"),
        }
    }

    fn is_on(self, config: &Config) -> bool {
        match self {
            Self::Nothing => true,
            Self::FullUpdate => config.sudo.full_update,
            Self::All => config.sudo.all,
        }
    }
}

fn setup(full_update: bool, all: bool) -> Result<()> {
    let more = if all { More::All } else if full_update { More::FullUpdate } else { More::Nothing };
    let user = std::env::var("USER").or_else(|_| std::env::var("LOGNAME")).unwrap_or_default();
    if user.is_empty() || user == "root" {
        return Err(Usage("Run `omakai sudo setup` as the user Omakai runs for, not as root.".into()).into());
    }
    match more {
        More::All => {
            say("This lets Omakai run any command with sudo, as the model writes it, and Omarchy commands that need root.");
            say(&format!("It adds a sudoers rule that lets {user} run anything as root without a password, always, for every program running as {user}, not only Omakai."));
            say("With bypass mode on, such commands run without asking you, also from a channel. What Omakai refuses outright (erasing a disk, deleting the system, powering off) stays refused.");
        }
        _ => {
            say(&format!("This lets Omakai {WHAT} as root, and nothing else."));
            say(&format!("It installs {ROOT_HELPER} and a sudoers rule that lets {user} run it without a password."));
            say(&format!("Any program running as {user} can then do those three things without a password, not only Omakai."));
        }
    }
    if more == More::FullUpdate {
        say("With --full-update, Omakai can also run `omarchy update`, the whole update. The updater needs root for many different things, so while one runs, for at most 2 hours 15 minutes, sudo asks for no password at all.");
        say(&format!("Any program running as {user} can start that. On this machine {user} is then as good as root."));
    }
    say("sudo asks for your password now.");
    match more.word() {
        Some(word) => as_root(&["install", &user, word])?,
        None => as_root(&["install", &user])?,
    }
    if !rule_works() {
        return Err(anyhow!("the helper was installed, but sudo still asks for a password to run it. Look at /etc/sudoers.d/omakai-root, or undo with: omakai sudo remove"));
    }
    let path = Config::path();
    let turned_on = turn_on(&path, more)?;
    // The rules for what this setup leaves out are gone from the machine: the file must
    // not go on saying they are there, or the daemon offers what sudo then refuses.
    let left_out: &[&'static str] = match more {
        More::All => &[],
        More::FullUpdate => &["all"],
        More::Nothing => &["all", "full_update"],
    };
    for key in turn_off(&path, left_out)? {
        say(&format!("`{key} = true` under `[sudo]` in {} is now `{key} = false`: this setup does not include it.", path.display()));
    }
    match (turned_on, more.key()) {
        (true, _) => say("Root is set up and turned on in config.toml. Start using it with: omakai daemon restart"),
        (false, None) => say(&format!("Root is set up. Turn it on: under `[sudo]` in {} set `enabled = true`, then: omakai daemon restart", path.display())),
        (false, Some(key)) => say(&format!("Root is set up. Turn it on: under `[sudo]` in {} set `enabled = true` and `{key} = true`, then: omakai daemon restart", path.display())),
    }
    Ok(())
}

/// Turn root on in a config file: `[sudo] enabled = true`, and the line for `more`. A file
/// with no `[sudo]` table gets one. A table that already says `enabled = true` gets the
/// one missing line, right under its heading. Any other table is the user's to edit:
/// returns false and changes nothing.
fn turn_on(path: &Path, more: More) -> Result<bool> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    let config: Config = toml::from_str(&text).with_context(|| format!("invalid config {}", path.display()))?;
    if config.sudo.enabled && more.is_on(&config) {
        return Ok(true);
    }
    let heading = text.lines().position(|l| l.trim() == "[sudo]");
    let has_table = text.lines().any(|l| l.trim_start().starts_with("[sudo]"));
    let new = match (heading, more.key()) {
        // On already, and the line for `more` is not written anywhere in the file.
        (Some(at), Some(key)) if config.sudo.enabled && !text.lines().any(|l| l.trim_start().starts_with(key)) => {
            let mut lines: Vec<&str> = text.lines().collect();
            let line = format!("{key} = true");
            lines.insert(at + 1, &line);
            let mut joined = lines.join("\n");
            joined.push('\n');
            joined
        }
        _ if has_table => return Ok(false),
        (_, key) => {
            let gap = if text.is_empty() || text.ends_with("\n\n") { "" } else if text.ends_with('\n') { "\n" } else { "\n\n" };
            let line = key.map(|k| format!("{k} = true\n")).unwrap_or_default();
            format!("{text}{gap}# Omakai may run commands as root: see `omakai sudo`.\n[sudo]\nenabled = true\n{line}")
        }
    };
    // Never leave a file the daemon cannot read.
    toml::from_str::<Config>(&new).with_context(|| format!("the change would break {}", path.display()))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    std::fs::write(path, new).with_context(|| format!("cannot write {}", path.display()))?;
    Ok(true)
}

/// Take settings back in a config file: a line `key = true` in the `[sudo]` table becomes
/// `key = false`, for each of `keys` that is on. Every other byte of the file stays.
/// Returns the keys that were changed.
fn turn_off(path: &Path, keys: &[&'static str]) -> Result<Vec<&'static str>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    let before: toml::Table = toml::from_str(&text).with_context(|| format!("invalid config {}", path.display()))?;
    let on: Vec<&'static str> =
        keys.iter().copied().filter(|key| before.get("sudo").and_then(|sudo| sudo.get(key)).and_then(toml::Value::as_bool) == Some(true)).collect();
    if on.is_empty() {
        return Ok(on);
    }
    let mut wanted = before.clone();
    if let Some(toml::Value::Table(sudo)) = wanted.get_mut("sudo") {
        for key in &on {
            sudo.insert((*key).to_string(), toml::Value::Boolean(false));
        }
    }
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    // A line `[sudo]` can also be text inside a multi-line string, and a commented line is
    // no setting. So each candidate heading is tried, and the one kept is the one whose
    // edit reads back as exactly the file that was meant.
    for (heading, _) in lines.iter().enumerate().filter(|(_, line)| is_heading(line, "sudo")) {
        let mut new = String::with_capacity(text.len() + on.len());
        let mut inside = false;
        for (at, line) in lines.iter().enumerate() {
            if at == heading {
                inside = true;
            } else if inside && line.trim_start().starts_with('[') {
                inside = false;
            } else if inside && let Some(changed) = on.iter().find_map(|key| set_false(line, key)) {
                new.push_str(&changed);
                continue;
            }
            new.push_str(line);
        }
        if toml::from_str::<toml::Table>(&new).is_ok_and(|after| after == wanted) {
            std::fs::write(path, new).with_context(|| format!("cannot write {}", path.display()))?;
            return Ok(on);
        }
    }
    let wanted = on.iter().map(|key| format!("`{key} = false`")).collect::<Vec<_>>().join(" and ");
    Err(anyhow!(
        "the sudoers rules are changed, but {} still turns on more than is set up, written in a way Omakai does not edit. Set {wanted} under `[sudo]` there, then: omakai daemon restart",
        path.display()
    ))
}

/// True for the line that opens table `name`: `[name]`, with spaces or a comment after it.
pub(crate) fn is_heading(line: &str, name: &str) -> bool {
    line.trim().strip_prefix('[').and_then(|rest| rest.split_once(']')).is_some_and(|(inside, after)| {
        let after = after.trim();
        inside.trim() == name && (after.is_empty() || after.starts_with('#'))
    })
}

/// `key = true` with `false` in its place, keeping the indent, the spacing, a comment
/// after it and the line ending. `None` for any other line.
fn set_false(line: &str, key: &str) -> Option<String> {
    let blank = [' ', '\t'];
    let value = line.trim_start_matches(blank).strip_prefix(key)?.trim_start_matches(blank).strip_prefix('=')?.trim_start_matches(blank);
    let tail = value.strip_prefix("true")?;
    if !(tail.trim().is_empty() || tail.trim_start().starts_with('#')) {
        return None;
    }
    let head = &line[..line.len() - value.len()];
    Some(format!("{head}false{tail}"))
}

fn remove() -> Result<()> {
    say("This removes Omakai's root helper and its sudoers rules. sudo asks for your password now.");
    as_root(&["remove"])?;
    let path = Config::path();
    // Nothing of these is on the machine any more: do not leave the file saying it is.
    match turn_off(&path, &["all", "full_update"]) {
        Ok(keys) => {
            for key in keys {
                say(&format!("`{key} = true` under `[sudo]` in {} is now `{key} = false`.", path.display()));
            }
        }
        Err(e) => say(&format!("Removed, but {e}")),
    }
    say(&format!("Removed. Omakai's root commands now fail until set up again. To stop offering them, set `enabled = false` under `[sudo]` in {}, then: omakai daemon restart", path.display()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turning_on_adds_the_table_once_and_leaves_an_existing_one_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // No file yet.
        assert!(turn_on(&path, More::Nothing).unwrap());
        assert!(Config::load_from(&path).unwrap().sudo.enabled);
        // Again: nothing is added twice.
        let before = std::fs::read_to_string(&path).unwrap();
        assert!(turn_on(&path, More::Nothing).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        // Other settings stay, with or without a final newline.
        std::fs::write(&path, "[agent]\nmax_steps = 9").unwrap();
        assert!(turn_on(&path, More::Nothing).unwrap());
        let config = Config::load_from(&path).unwrap();
        assert!(config.sudo.enabled && config.agent.max_steps == 9);
        // A table the user wrote, turned off, is theirs.
        std::fs::write(&path, "[sudo]\nenabled = false\n").unwrap();
        assert!(!turn_on(&path, More::Nothing).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[sudo]\nenabled = false\n");
    }

    #[test]
    fn the_full_update_is_turned_on_only_when_asked_and_never_in_a_table_the_user_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        assert!(turn_on(&path, More::FullUpdate).unwrap());
        let sudo = Config::load_from(&path).unwrap().sudo;
        assert!(sudo.enabled && sudo.full_update);
        // Asking again changes nothing; asking for less does not take it away either.
        let before = std::fs::read_to_string(&path).unwrap();
        assert!(turn_on(&path, More::FullUpdate).unwrap() && turn_on(&path, More::Nothing).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        // Root on without the full update: the one missing line goes under the heading, and the rest stays.
        std::fs::write(&path, "[agent]\nmax_steps = 9\n\n[sudo]\nenabled = true\ntimeout_secs = 60\n").unwrap();
        assert!(turn_on(&path, More::FullUpdate).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[agent]\nmax_steps = 9\n\n[sudo]\nfull_update = true\nenabled = true\ntimeout_secs = 60\n");
        // The same for all of root, beside what is there.
        assert!(turn_on(&path, More::All).unwrap());
        let sudo = Config::load_from(&path).unwrap().sudo;
        assert!(sudo.enabled && sudo.full_update && sudo.all && sudo.timeout_secs == 60);
        // A table turned off, or one that says `all = false`, is the user's.
        for theirs in ["[sudo]\nenabled = false\n", "[sudo]\nenabled = true\nall = false\n"] {
            std::fs::write(&path, theirs).unwrap();
            assert!(!turn_on(&path, More::All).unwrap());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), theirs);
        }
        // Plain setup never turns it on.
        std::fs::remove_file(&path).unwrap();
        assert!(turn_on(&path, More::Nothing).unwrap());
        assert!(!Config::load_from(&path).unwrap().sudo.full_update);
    }

    #[test]
    fn a_setup_that_leaves_something_out_turns_it_off_in_the_file_and_touches_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let sudo = |path: &Path| Config::load_from(path).unwrap().sudo;
        // No file, or nothing on: nothing happens.
        assert!(turn_off(&path, &["all", "full_update"]).unwrap().is_empty() && !path.exists());
        std::fs::write(&path, "[sudo]\nenabled = true\nall = false\n").unwrap();
        assert!(turn_off(&path, &["all", "full_update"]).unwrap().is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[sudo]\nenabled = true\nall = false\n");

        // Only the asked keys, only in the table, and every other byte stays: the indent,
        // the spacing, the comment, the table after it.
        let before = "# mine\n[agent]\nmax_steps = 9\n\n[sudo] # root\nenabled = true\n  all   =  true   # for the laptop\nfull_update=true\ntimeout_secs = 60\n\n[sandbox]\nshell = true\n";
        std::fs::write(&path, before).unwrap();
        assert_eq!(turn_off(&path, &["all"]).unwrap(), ["all"]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before.replace("  all   =  true   # for", "  all   =  false   # for"));
        assert!(sudo(&path).enabled && !sudo(&path).all && sudo(&path).full_update && sudo(&path).timeout_secs == 60);
        assert_eq!(turn_off(&path, &["all", "full_update"]).unwrap(), ["full_update"]);
        assert!(sudo(&path).enabled && !sudo(&path).all && !sudo(&path).full_update);
        assert!(std::fs::read_to_string(&path).unwrap().contains("full_update=false\ntimeout_secs = 60\n\n[sandbox]\nshell = true\n"));

        // A commented line is not a setting, and a `[sudo]` inside a string is not the table.
        let before = "[agent]\nnote = \"\"\"\n[sudo]\nall = true\n\"\"\"\n\n[sudo]\n# all = true\nenabled = true\nall = true\n";
        std::fs::write(&path, before).unwrap();
        assert_eq!(turn_off(&path, &["all", "full_update"]).unwrap(), ["all"]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[agent]\nnote = \"\"\"\n[sudo]\nall = true\n\"\"\"\n\n[sudo]\n# all = true\nenabled = true\nall = false\n");

        // A file with Windows line endings keeps them.
        std::fs::write(&path, "[sudo]\r\nenabled = true\r\nall = true\r\nfull_update = true\r\n").unwrap();
        assert_eq!(turn_off(&path, &["all", "full_update"]).unwrap(), ["all", "full_update"]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[sudo]\r\nenabled = true\r\nall = false\r\nfull_update = false\r\n");

        // Written some other way: nothing is changed, and the error says what to set.
        for theirs in ["sudo = { enabled = true, all = true }\n", "sudo.enabled = true\nsudo.all = true\n", "[sudo]\nenabled = true\n\"all\" = true\n"] {
            std::fs::write(&path, theirs).unwrap();
            let error = turn_off(&path, &["all"]).unwrap_err().to_string();
            assert!(error.contains("`all = false`") && error.contains("omakai daemon restart"), "{error}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), theirs);
        }
    }

    #[test]
    fn status_does_not_say_all_of_root_is_on_when_sudo_would_ask_for_a_password() {
        let config = Path::new("config.toml");
        let all = SudoConfig { enabled: true, all: true, ..SudoConfig::default() };
        assert!(status_text(&all, true, true, config).starts_with("Root is on, all of it:"));
        for (helper, free) in [(true, false), (false, false)] {
            let text = status_text(&all, helper, free, config);
            assert!(text.contains("asks for a password") && text.contains("omakai sudo setup --all") && !text.starts_with("Root is on, all of it:"), "{text}");
        }
        // The narrower setups say what they always said.
        let three = SudoConfig { enabled: true, ..SudoConfig::default() };
        assert!(status_text(&three, true, false, config).contains("Nothing else runs as root"));
        assert!(status_text(&three, false, false, config).ends_with("omakai sudo setup"));
        assert!(status_text(&SudoConfig::default(), false, false, config).starts_with("Root is off:"));
    }

    #[test]
    fn the_helper_names_the_path_the_rule_allows() {
        assert!(SETUP.contains("helper=$dir/omakai-root") && SETUP.contains("dir=/usr/local/lib/omakai"));
        assert_eq!(ROOT_HELPER, "/usr/local/lib/omakai/omakai-root");
    }

    #[test]
    fn the_helper_refuses_whatever_is_not_a_plain_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("omakai-root");
        std::fs::write(&path, HELPER).unwrap();
        let run = |args: &[&str]| Command::new("sh").arg(&path).args(args).output().unwrap();
        // Each of these stops before pacman or systemctl would be reached.
        for args in [
            &["install"][..], &["install", "--config", "x"], &["install", "-U"], &["install", "../x"], &["install", "a;b"], &["install", ".x"], &["install", "a b"],
            &["update", "now"], &["restart"], &["restart", "sddm"], &["restart", "getty@tty1.service"], &["restart", "user@1000"], &["restart", "--root=/x"],
            // Only a service is restarted, and not one that is a power state or the session.
            &["restart", "poweroff.target"], &["restart", "reboot.target"], &["restart", "halt.target"], &["restart", "kexec.target"],
            &["restart", "emergency.target"], &["restart", "rescue.target"], &["restart", "user.slice"], &["restart", "session-2.scope"],
            &["restart", "sshd.socket"], &["restart", "home.mount"], &["restart", "fstrim.timer"], &["restart", "cups.path"], &["restart", "x.device"],
            &["restart", "systemd-poweroff.service"], &["restart", "systemd-reboot"], &["restart", "systemd-halt"], &["restart", "systemd-kexec.service"],
            &["restart", "systemd-soft-reboot"], &["restart", "systemd-suspend"], &["restart", "systemd-hibernate.service"], &["restart", "systemd-hybrid-sleep"],
            &["restart", "emergency"], &["restart", "rescue.service"], &["restart", "autovt@tty1"], &["restart", "autovt@tty2.service"],
            &["restart", "bluetooth", "poweroff.target"],
            &["remove", "htop"], &["bash"], &[],
            // The full update: refused without its one word, or with a wrong one.
            &["update-window"], &["update-window", "open", "x"], &["update-window", "forever"],
        ] {
            let out = run(args);
            assert_eq!(out.status.code(), Some(64), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
            assert!(out.stdout.is_empty(), "{args:?}");
        }
        let out = run(&["check"]);
        assert!(out.status.success() && out.stdout == b"ok\n");
    }
}
