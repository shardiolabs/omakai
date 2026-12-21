//! `omakai model setup`: get a local model working on a machine that has none.
//!
//! Four things have to be there before a shipped recipe runs: Keystone (the program that
//! runs model servers, called CapyCTL before 0.5.0), a llama.cpp `llama-server` registered
//! with it as the engine `llamacpp`, Keystone running as a service, and the model itself.
//! Each step looks first and does nothing when its part is in place, so the command can be
//! run again at any time. Nothing is downloaded, built or started without a yes.
//!
//! A machine that has CapyCTL keeps it: its binary, unit and key are used under their old
//! names. Keystone is what is installed when neither is there; it does not read CapyCTL's
//! state, so it is never put in place of a CapyCTL that works.
//!
//! The engine comes before the service: the standalone role refuses to start while no
//! engine is registered, and `engine add` works without a running role.
//!
//! Everything outside this process (programs, files, the terminal, the clock, the
//! daemon) is reached through [`World`], so the tests run the whole flow against a
//! machine that is only described.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use omakai_core::Config;
use omakai_model::capyctl::{self, Program};
use omakai_proto::{Call, Event, RecipeInfo, Reply, State, paths};

use crate::client::{Client, unexpected};
use crate::commands::{find_in_path, say};
use crate::render;
use crate::sudo::is_heading;

/// The oldest version the shipped recipes run on: CapyCTL 0.2.3. Every Keystone is newer.
const MIN_CAPYCTL: [u32; 3] = [0, 2, 3];
/// Keystone's installer, as its README names it. It checks what it downloads against the
/// release's `SHA256SUMS`, and with `--systemd standalone` writes the user unit
/// `keystone-standalone` (the server and one host together), which it does not start.
/// CapyCTL's old address now installs only CapyCTL 0.4.0.
const INSTALLER_URL: &str = "https://labs.shardio.ai/keystone/install.sh";
const KEYSTONE_SITE: &str = "https://github.com/shardiolabs/keystone";
/// The engine name the shipped recipes ask for in `deployment.yaml`.
const ENGINE: &str = "llamacpp";

/// The llama.cpp release that is built when the machine has no `llama-server`. A release
/// tag, never `master`, and the commit that tag points at, so a tag that was moved is
/// refused. To update: take the newest tag Keystone's engine guide lists as audited
/// (`docs/guide/engines.md` in its repository), read its commit with
/// `git ls-remote https://github.com/ggml-org/llama.cpp 'refs/tags/<tag>^{}'`, change both
/// constants together, and build once on a machine with an NVIDIA GPU. llama.cpp
/// publishes no prebuilt `llama-server` with CUDA for Linux, which is why it is built.
const LLAMA_CPP_TAG: &str = "v1.1.0";
const LLAMA_CPP_COMMIT: &str = "171527522610996f5f0acf12334e185156ca8f44";
const LLAMA_CPP_REPO: &str = "https://github.com/ggml-org/llama.cpp";

/// How long Keystone may take to answer after its service was started, and how often it is asked.
const SERVICE_WAIT: Duration = Duration::from_secs(60);
const SERVICE_POLL: Duration = Duration::from_secs(1);
/// How long the daemon may take to come back after a restart.
const DAEMON_WAIT: Duration = Duration::from_secs(15);
const DAEMON_POLL: Duration = Duration::from_millis(250);

const AGAIN: &str = "Then run `omakai model setup` again; it continues where it stopped.";

pub struct Options {
    /// Answer yes to every question.
    pub yes: bool,
    /// Change nothing; say what is there and what is missing.
    pub check: bool,
}

/// What a program printed and how it ended. `code` is `None` when it could not be
/// started, did not answer in time, or was killed.
#[derive(Debug, Clone, Default)]
pub(crate) struct Ran {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl Ran {
    fn ok(&self) -> bool {
        self.code == Some(0)
    }

    fn mentions(&self, needle: &str) -> bool {
        self.stdout.contains(needle) || self.stderr.contains(needle)
    }

    /// The last lines of what it said, for a message.
    fn said(&self) -> String {
        let text = if self.stderr.trim().is_empty() { self.stdout.trim() } else { self.stderr.trim() };
        if text.is_empty() {
            return "it printed nothing".into();
        }
        let tail: Vec<&str> = text.lines().rev().take(4).collect();
        tail.into_iter().rev().collect::<Vec<_>>().join("\n")
    }
}

/// The directories and files the setup reads and writes.
#[derive(Debug, Clone)]
pub(crate) struct Places {
    pub home: PathBuf,
    /// Omakai's data directory: a llama.cpp built here lives under it.
    pub data: PathBuf,
    pub config_file: PathBuf,
    /// A directory of this user's own for the downloaded installer script.
    pub scratch: PathBuf,
}

impl Places {
    /// Where Keystone's installer puts it.
    fn local_keystone(&self) -> PathBuf {
        self.home.join(".local/bin/keystone")
    }

    fn local_capyctl(&self) -> PathBuf {
        self.home.join(".local/bin/capyctl")
    }

    /// Where a standalone role keeps its API key, per the README of each.
    fn credentials(&self, program: Program) -> PathBuf {
        program.credentials(&self.home)
    }

    fn llama_source(&self) -> PathBuf {
        self.data.join("llama.cpp").join(LLAMA_CPP_TAG)
    }

    /// The binary stays in its build directory: it loads the libraries beside it, and
    /// Keystone fingerprints them together.
    fn llama_server(&self) -> PathBuf {
        self.llama_source().join("build/bin/llama-server")
    }

    /// A path as the user would write it.
    fn show(&self, path: &Path) -> String {
        match path.strip_prefix(&self.home) {
            Ok(rest) if !self.home.as_os_str().is_empty() && self.home != Path::new("/") => format!("~/{}", rest.display()),
            _ => path.display().to_string(),
        }
    }
}

/// A recipe as this process sees it, without the daemon.
#[derive(Debug, Clone)]
pub(crate) struct LocalRecipe {
    pub info: RecipeInfo,
    /// The file that exists once the model is downloaded.
    pub check_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Machine {
    pub gpu_mib: Option<u32>,
    pub ram_mib: Option<u32>,
    pub recipes: Vec<LocalRecipe>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Daemon {
    Down,
    /// `model` is the model that can be used now: running, or asleep and loaded on demand.
    Up { model: Option<String> },
}

/// Everything outside this process.
pub(crate) trait World {
    fn places(&self) -> &Places;
    /// The first executable called `name` on `PATH`.
    fn find(&self, name: &str) -> Option<PathBuf>;
    fn exists(&self, path: &Path) -> bool;
    /// The file a path leads to, with links followed. Keystone refuses to register a link.
    fn resolve(&self, path: &Path) -> PathBuf;
    /// How many compile jobs to run at once.
    fn jobs(&self) -> usize;
    async fn machine(&mut self) -> Machine;
    /// Run a program and keep what it prints.
    async fn run(&mut self, program: &Path, args: &[&str], timeout: Duration) -> Ran;
    /// Run a program that writes to the terminal itself, so a long step shows its progress.
    async fn show(&mut self, program: &Path, args: &[&str]) -> Ran;
    fn say(&mut self, line: &str);
    /// Ask a yes or no question. `default` is the answer to an empty line.
    async fn ask(&mut self, question: &str, default: bool) -> bool;
    async fn pause(&mut self, time: Duration);
    async fn daemon(&mut self) -> Daemon;
    async fn models(&mut self) -> Result<Vec<RecipeInfo>>;
    /// Switch to a model, downloading it first when needed. Returns the model as shown.
    async fn use_model(&mut self, name: &str) -> Result<String>;
}

// ---- looking ----

/// How to call the program that was found: Keystone, or CapyCTL on a machine that has it.
#[derive(Debug, Clone)]
struct Capy {
    path: PathBuf,
    program: Program,
    version: String,
    /// `--config <file>` when the settings name a server document.
    extra: Vec<String>,
}

enum CapyState {
    Missing,
    Old { path: PathBuf, version: String },
    Broken { path: PathBuf, said: String },
    Ready(Capy),
}

/// "Keystone" or "CapyCTL", as the binary at `path` is called.
fn name_of(path: &Path) -> &'static str {
    Program::of(path).name()
}

/// `1.2.3` from `keystone 1.2.3`, `capyctl 1.2.3`, `v1.2.3` or `1.2.3-rc1`.
fn parse_version(text: &str) -> Option<[u32; 3]> {
    text.split_whitespace().find_map(|word| {
        let mut parts = word.trim_start_matches('v').splitn(3, '.');
        let number = |part: Option<&str>| {
            let digits: String = part?.chars().take_while(char::is_ascii_digit).collect();
            digits.parse::<u32>().ok()
        };
        Some([number(parts.next())?, number(parts.next())?, number(parts.next())?])
    })
}

fn dotted(version: [u32; 3]) -> String {
    format!("{}.{}.{}", version[0], version[1], version[2])
}

/// Whether the engine listing has a profile called `name`. The JSON shape is not
/// part of what Omakai was tested against, so any object named so counts; a plain table
/// is read by its words.
fn lists_engine(output: &str, name: &str) -> bool {
    fn named(value: &serde_json::Value, name: &str) -> bool {
        match value {
            serde_json::Value::Object(map) => {
                // A row's own name is `name` or `profile`. CapyCTL 0.2.3 gives neither and
                // calls it `engine`; beside a name, `engine` is only the kind of engine.
                let own = ["name", "profile"].iter().find_map(|key| map.get(*key).and_then(serde_json::Value::as_str));
                own.or_else(|| map.get("engine").and_then(serde_json::Value::as_str)) == Some(name)
                    || map.iter().any(|(key, inner)| (key == name && inner.is_object()) || named(inner, name))
            }
            serde_json::Value::Array(items) => items.iter().any(|item| named(item, name)),
            _ => false,
        }
    }
    match serde_json::from_str::<serde_json::Value>(output) {
        Ok(value) => named(&value, name),
        Err(_) => output.lines().any(|line| line.split_whitespace().any(|word| word == name)),
    }
}

async fn capy_run<W: World>(world: &mut W, capy: &Capy, args: &[&str], timeout: Duration) -> Ran {
    let mut all: Vec<&str> = args.to_vec();
    all.extend(capy.extra.iter().map(String::as_str));
    world.run(&capy.path, &all, timeout).await
}

/// The program to use, looked for as the daemon does (`capyctl::candidates`: the one the
/// settings name, else `keystone` and then `capyctl`, each on `PATH` and in `~/.local/bin`),
/// then where the installer puts it. One that is new enough wins over an older one found
/// first, which is what is left on `PATH` after the installer added a newer copy.
async fn look_capyctl<W: World>(world: &mut W, config: &Config) -> CapyState {
    let places = world.places().clone();
    let mut candidates = capyctl::candidates(&config.capyctl.binary, &places.home, |name| world.find(name));
    for local in [places.local_keystone(), places.local_capyctl()] {
        if !candidates.contains(&local) {
            candidates.push(local);
        }
    }
    candidates.retain(|path| world.exists(path));

    let extra: Vec<String> = config.capyctl.server_config.iter().flat_map(|file| ["--config".to_string(), file.display().to_string()]).collect();
    let mut lesser = CapyState::Missing;
    for path in candidates {
        let ran = world.run(&path, &["--version"], Duration::from_secs(10)).await;
        let found = match parse_version(&ran.stdout).or_else(|| parse_version(&ran.stderr)).filter(|_| ran.ok()) {
            Some(version) if version >= MIN_CAPYCTL => return CapyState::Ready(Capy { program: Program::of(&path), path, version: dotted(version), extra }),
            Some(version) => CapyState::Old { path, version: dotted(version) },
            None => CapyState::Broken { path, said: ran.said() },
        };
        if matches!(lesser, CapyState::Missing) {
            lesser = found;
        }
    }
    lesser
}

/// Whether an engine called `llamacpp` is registered on this machine. `engine list` reads
/// the program's own files, so it answers before the service has ever run. A listing that
/// fails counts as no: `engine add` then says what is wrong.
async fn engine_registered<W: World>(world: &mut W, capy: &Capy) -> bool {
    let json = capy_run(world, capy, &["engine", "list", "--json"], Duration::from_secs(30)).await;
    if json.ok() {
        return lists_engine(&json.stdout, ENGINE);
    }
    // `engine list` reads the host's own document. Where the settings name a server
    // document instead (one set up by hand, as a server and a host), it fails, and
    // the server is the one to ask.
    let served = capy_run(world, capy, &["list", "engines", "--json"], Duration::from_secs(30)).await;
    if served.ok() {
        return lists_engine(&served.stdout, ENGINE);
    }
    // Neither could be asked for JSON: an older CapyCTL prints a table.
    let table = capy_run(world, capy, &["engine", "list"], Duration::from_secs(30)).await;
    table.ok() && lists_engine(&table.stdout, ENGINE)
}

/// Asks the server for its deployments. An answer means it runs, however it was started.
async fn server_answers<W: World>(world: &mut W, capy: &Capy) -> Result<(), String> {
    let ran = capy_run(world, capy, &["list", "deployments", "--json"], Duration::from_secs(15)).await;
    if ran.ok() { Ok(()) } else { Err(ran.said()) }
}

async fn unit_installed<W: World>(world: &mut W, systemctl: &Path, unit: &str) -> bool {
    world.run(systemctl, &["--user", "cat", &format!("{unit}.service")], Duration::from_secs(15)).await.ok()
}

async fn unit_active<W: World>(world: &mut W, systemctl: &Path, unit: &str) -> bool {
    world.run(systemctl, &["--user", "is-active", "--quiet", &format!("{unit}.service")], Duration::from_secs(15)).await.ok()
}

/// The shipped recipe to set up on this machine, or why none fits.
fn fitting(machine: &Machine) -> Result<&LocalRecipe, String> {
    let shipped: Vec<&LocalRecipe> = machine.recipes.iter().filter(|r| r.info.provider == "capyctl" && r.info.source == "shipped" && !r.info.optional).collect();
    if shipped.is_empty() {
        return Err("none of the model recipes that ship with Omakai was found, so there is nothing to set up. Reinstall Omakai".into());
    }
    // The recipe code never rules a recipe out over hardware it cannot read, which is
    // right for a model already there. Here it would start a 20 GB download for a
    // machine that may have no GPU at all.
    if machine.gpu_mib.is_none() {
        return Err("no NVIDIA GPU was found (nvidia-smi did not answer), and the models that ship with Omakai need one".into());
    }
    let rows: Vec<RecipeInfo> = machine.recipes.iter().map(|r| r.info.clone()).collect();
    match omakai_model::recommended(&rows).map(|index| &machine.recipes[index]) {
        Some(recipe) if recipe.info.provider == "capyctl" => Ok(recipe),
        _ => {
            let why: Vec<String> = shipped.iter().filter_map(|r| Some(format!("{} {}", r.info.name, r.info.unfit_reason.as_deref()?))).collect();
            Err(format!("no model that ships with Omakai fits this machine: {}", why.join("; ")))
        }
    }
}

/// What works on a machine no shipped recipe fits.
fn alternatives<W: World>(world: &W, config: &Config) -> Vec<String> {
    let mut lines = vec![];
    if world.find(&config.omarchy_models.binary).is_some() {
        lines.push("one of Omarchy's local models: set one up with `omarchy models`, then pick it with `omakai model`".to_string());
    }
    lines.push("a model on another machine or service, through any OpenAI-compatible server: omakai model endpoint add <name> <url> --model <id>".to_string());
    lines
}

fn describe(machine: &Machine) -> String {
    let gpu = machine.gpu_mib.map_or("no NVIDIA GPU found".to_string(), |mib| format!("NVIDIA GPU with {mib} MiB"));
    match machine.ram_mib {
        Some(ram) => format!("{gpu}, {ram} MiB of RAM"),
        None => gpu,
    }
}

/// What is needed to build llama.cpp and is not there, each with the command that installs it.
fn missing_build_tools<W: World>(world: &W) -> Vec<(&'static str, &'static str)> {
    let any = |names: &[&str]| names.iter().any(|name| world.find(name).is_some());
    let mut missing = vec![];
    if !any(&["git"]) {
        missing.push(("git", "sudo pacman -S git"));
    }
    if !any(&["cmake"]) {
        missing.push(("cmake", "sudo pacman -S cmake"));
    }
    if !any(&["c++", "g++", "clang++"]) {
        missing.push(("a C++ compiler", "sudo pacman -S gcc"));
    }
    if !any(&["make", "ninja"]) {
        missing.push(("make", "sudo pacman -S make"));
    }
    if nvcc(world).is_none() {
        missing.push(("the CUDA toolkit (nvcc)", "sudo pacman -S cuda"));
    }
    missing
}

/// The CUDA compiler. Arch's `cuda` package installs under `/opt/cuda` and only a new
/// login shell has it on `PATH`, so the usual places are looked at as well.
fn nvcc<W: World>(world: &W) -> Option<PathBuf> {
    world.find("nvcc").or_else(|| ["/opt/cuda/bin/nvcc", "/usr/local/cuda/bin/nvcc"].iter().map(PathBuf::from).find(|path| world.exists(path)))
}

/// The `[capyctl]` settings the daemon needs to find what was set up and is not told yet.
fn wanted_settings<W: World>(world: &W, config: &Config, capy: &Capy) -> Vec<(&'static str, String)> {
    let mut wanted = vec![];
    // The daemon looks the program up by name, as `capyctl::candidates` says. One it would
    // not come to first has to be named in full.
    let by_name = Path::new(&config.capyctl.binary).components().count() == 1;
    let daemon_finds = capyctl::candidates(&config.capyctl.binary, &world.places().home, |name| world.find(name)).into_iter().find(|path| world.exists(path));
    if by_name && daemon_finds.as_deref() != Some(capy.path.as_path()) {
        wanted.push(("binary", capy.path.display().to_string()));
    }
    // A standalone role asks for its API key on every request.
    let credentials = world.places().credentials(capy.program);
    if config.capyctl.api_key_file.is_none() && world.exists(&credentials) {
        wanted.push(("api_key_file", credentials.display().to_string()));
    }
    wanted
}

/// Settings the user has that lead the daemon elsewhere than to the program found: a
/// `binary` path that is not it, or the API key of the other program (CapyCTL's, while
/// Keystone is the one found, as after Keystone was installed beside it). Setup never
/// changes a value that is there, so what to change is only said.
fn stale_settings<W: World>(world: &W, config: &Config, capy: &Capy) -> Option<String> {
    let places = world.places();
    let mut problems = vec![];
    let named = Path::new(&config.capyctl.binary);
    if named.components().count() > 1 {
        let expanded = paths::expand_tilde_in(named, &places.home);
        if expanded != capy.path {
            problems.push(format!(
                "config.toml sets `binary` under `[capyctl]` to {}, and the {} to use is {}. Change it to that, or remove the line",
                places.show(&expanded),
                capy.program.name(),
                places.show(&capy.path)
            ));
        }
    }
    let other = if capy.program == Program::Keystone { Program::Capyctl } else { Program::Keystone };
    if config.capyctl.api_key_file.as_deref().map(|p| paths::expand_tilde_in(p, &places.home)) == Some(places.credentials(other)) {
        problems.push(format!(
            "config.toml names {}'s API key ({}), and the program found is {}. Change `api_key_file` under `[capyctl]` to {}",
            other.name(),
            places.show(&places.credentials(other)),
            capy.program.name(),
            places.show(&places.credentials(capy.program))
        ));
    }
    if problems.is_empty() {
        None
    } else {
        Some(format!("{}, then: omakai daemon restart", problems.join("; ")))
    }
}

#[derive(Debug, PartialEq)]
enum Wrote {
    /// Every key was there already.
    Nothing,
    Keys(Vec<&'static str>),
    /// `capyctl` is written in a way that is not edited: the file is as it was.
    ByHand,
}

/// Add settings to the `[capyctl]` table of a config file. Only a key the file does not
/// have is added: one the user wrote stays, whatever it says. A file with no `[capyctl]`
/// table gets one at its end; a table that is there gets the lines right under its
/// heading. Every other byte stays, and a file that would no longer load, or would say
/// anything but the old settings plus the new lines, is not written.
fn write_capyctl(path: &Path, wanted: &[(&'static str, String)]) -> Result<Wrote> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    let before: toml::Table = toml::from_str(&text).with_context(|| format!("invalid config {}", path.display()))?;
    let table = match before.get("capyctl") {
        None => None,
        Some(toml::Value::Table(table)) => Some(table),
        Some(_) => return Ok(Wrote::ByHand),
    };
    let missing: Vec<&(&'static str, String)> = wanted.iter().filter(|(key, _)| table.is_none_or(|t| !t.contains_key(*key))).collect();
    if missing.is_empty() {
        return Ok(Wrote::Nothing);
    }
    let mut expected = before.clone();
    if let toml::Value::Table(capyctl) = expected.entry("capyctl").or_insert_with(|| toml::Value::Table(toml::Table::new())) {
        for (key, value) in &missing {
            capyctl.insert((*key).to_string(), toml::Value::String(value.clone()));
        }
    }
    let lines_with = |ending: &str| missing.iter().map(|(key, value)| format!("{key} = {}{ending}", toml::Value::String(value.clone()))).collect::<String>();
    let reads_as_meant = |new: &str| toml::from_str::<toml::Table>(new).is_ok_and(|after| after == expected) && toml::from_str::<Config>(new).is_ok();

    let new = if table.is_none() {
        let gap = if text.is_empty() || text.ends_with("\n\n") { "" } else if text.ends_with('\n') { "\n" } else { "\n\n" };
        Some(format!("{text}{gap}# Keystone (formerly CapyCTL), as `omakai model setup` found it.\n[capyctl]\n{}", lines_with("\n"))).filter(|new| reads_as_meant(new))
    } else {
        // A line `[capyctl]` can also be text inside a multi-line string, so each
        // candidate heading is tried and the one kept is the one that reads back right.
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        lines.iter().enumerate().filter(|(_, line)| is_heading(line, "capyctl")).find_map(|(heading, line)| {
            let ending = if line.ends_with("\r\n") { "\r\n" } else { "\n" };
            let mut new = lines[..=heading].concat();
            if !line.ends_with('\n') {
                new.push_str(ending);
            }
            new.push_str(&lines_with(ending));
            new.push_str(&lines[heading + 1..].concat());
            Some(new).filter(|new| reads_as_meant(new))
        })
    };
    let Some(new) = new else { return Ok(Wrote::ByHand) };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    std::fs::write(path, new).with_context(|| format!("cannot write {}", path.display()))?;
    Ok(Wrote::Keys(missing.iter().map(|(key, _)| *key).collect()))
}

/// The row of the daemon's list to set up: the one it recommends, when that is a Keystone
/// recipe, else the recipe this process picked.
fn recipe_row<'a>(rows: &'a [RecipeInfo], pick: &str) -> Option<&'a RecipeInfo> {
    rows.iter().find(|r| r.recommended && r.provider == "capyctl").or_else(|| rows.iter().find(|r| r.provider == "capyctl" && r.name == pick))
}

fn size(mib: Option<u32>) -> String {
    mib.map_or("a download of unknown size".to_string(), |mib| format!("about {:.0} GB", f64::from(mib) / 1024.0))
}

// ---- --check ----

/// Say what is there and what is missing, changing nothing. 0 when a model can be used.
async fn check<W: World>(world: &mut W) -> Result<i32> {
    let config = Config::load_from(&world.places().config_file)?;
    let mut missing = 0;
    let mut row = |world: &mut W, ok: bool, name: &str, text: &str| {
        if !ok {
            missing += 1;
        }
        world.say(&format!("{}  {name:<9} {text}", if ok { "ok" } else { "--" }));
    };

    let machine = world.machine().await;
    let pick = fitting(&machine).map(|recipe| recipe.info.name.clone());
    match &pick {
        Ok(name) => row(world, true, "hardware", &format!("{}; {name} fits", describe(&machine))),
        Err(why) => row(world, false, "hardware", &format!("{why}. What works here: {}", alternatives(world, &config).join("; or "))),
    }

    // The row is named after the program found; a machine with neither is told the new name.
    let capy = match look_capyctl(world, &config).await {
        CapyState::Ready(capy) => {
            let text = format!("{} at {}", capy.version, world.places().show(&capy.path));
            row(world, true, capy.program.command(), &text);
            Some(capy)
        }
        CapyState::Missing => {
            row(world, false, "keystone", "not installed (Keystone, formerly CapyCTL). Install it with: omakai model setup");
            None
        }
        CapyState::Old { path, version } => {
            let text = format!("{version} at {} is older than {}. Install Keystone with: omakai model setup", world.places().show(&path), dotted(MIN_CAPYCTL));
            row(world, false, Program::of(&path).command(), &text);
            None
        }
        CapyState::Broken { path, said } => {
            let text = format!("`{} --version` printed no version ({said}). Install Keystone with: omakai model setup", world.places().show(&path));
            row(world, false, Program::of(&path).command(), &text);
            None
        }
    };

    let mut complete = false;
    match &capy {
        None => {
            row(world, false, "engine", "not looked at: Keystone comes first");
            row(world, false, "service", "not looked at: Keystone comes first");
        }
        Some(capy) => {
            let (name, command, unit_name) = (capy.program.name(), capy.program.command(), capy.program.unit());
            let engine = engine_registered(world, capy).await;
            if engine {
                row(world, true, "engine", &format!("{ENGINE} is registered with {name}"));
            } else {
                let text = format!("no engine named {ENGINE}. Register a llama-server with: {command} engine add <path to llama-server> --name {ENGINE}. Or have one built with: omakai model setup");
                row(world, false, "engine", &text);
            }
            let service = server_answers(world, capy).await.is_ok();
            if service {
                row(world, true, "service", &format!("{name}'s server answers"));
            } else {
                let unit = match world.find("systemctl") {
                    Some(systemctl) => unit_installed(world, &systemctl, unit_name).await,
                    None => false,
                };
                let fix = if unit && engine { format!("Start it with: systemctl --user enable --now {unit_name}") } else { "Set it up with: omakai model setup".to_string() };
                row(world, false, "service", &format!("{name}'s server does not answer. {fix}"));
            }
            let wanted = wanted_settings(world, &config, capy);
            let wrong_key = stale_settings(world, &config, capy);
            if let Some(text) = &wrong_key {
                row(world, false, "settings", text);
            } else if wanted.is_empty() {
                row(world, true, "settings", &format!("config.toml has what the daemon needs to reach {name}"));
            } else {
                let keys: Vec<&str> = wanted.iter().map(|(key, _)| *key).collect();
                row(world, false, "settings", &format!("config.toml lacks `{}` under `[capyctl]`. Write it with: omakai model setup", keys.join("` and `")));
            }
            complete = engine && service && wanted.is_empty() && wrong_key.is_none();
        }
    }

    let usable = match world.daemon().await {
        Daemon::Up { model: Some(model) } => {
            row(world, true, "model", &model);
            true
        }
        Daemon::Up { model: None } => {
            let text = match &pick {
                Ok(name) if complete => format!("none running. Download and start the recommended one with: omakai model use {name}"),
                _ => "none running. Set one up with: omakai model setup".to_string(),
            };
            row(world, false, "model", &text);
            false
        }
        Daemon::Down => {
            row(world, false, "model", "unknown: the Omakai daemon is not running. Start it with: omakai daemon start");
            false
        }
    };

    // What the command is for is a model that answers. One that does, by any source,
    // leaves nothing to set up, whatever else this machine lacks.
    world.say("");
    if usable && missing > 0 {
        world.say("A model is running, so nothing has to be set up. The rows marked -- matter only for a local model through Keystone.");
    } else if usable {
        world.say("Nothing is missing.");
    } else if pick.is_err() {
        world.say("No local model fits this machine. Use one of the sources named above, then pick it with: omakai model");
    } else {
        world.say("Set up what is missing with: omakai model setup");
    }
    Ok(if usable { 0 } else { 1 })
}

// ---- doing ----

struct Setup<'w, W: World> {
    world: &'w mut W,
    yes: bool,
    /// The program found, once it is: what the later messages call it.
    program: Program,
    /// What this run changed, and what it found in place, for the closing lines.
    done: Vec<String>,
    there: Vec<String>,
}

impl<W: World> Setup<'_, W> {
    fn say(&mut self, line: &str) {
        self.world.say(line);
    }

    fn show(&self, path: &Path) -> String {
        self.world.places().show(path)
    }

    async fn ask(&mut self, question: &str, default: bool) -> bool {
        if self.yes {
            self.world.say(&format!("{question} yes (--yes)"));
            return true;
        }
        self.world.ask(question, default).await
    }

    async fn run(&mut self) -> Result<String> {
        let config = Config::load_from(&self.world.places().config_file)?;
        let pick = self.hardware(&config).await?;
        let capy = self.capyctl(&config).await?;
        self.program = capy.program;
        self.engine(&capy).await?;
        self.service(&capy).await?;
        let changed = self.settings(&config, &capy)?;
        self.model(&pick, changed).await
    }

    async fn hardware(&mut self, config: &Config) -> Result<LocalRecipe> {
        let machine = self.world.machine().await;
        match fitting(&machine) {
            Ok(recipe) => {
                self.say(&format!("This machine: {}. The model for it is {}.", describe(&machine), recipe.info.name));
                Ok(recipe.clone())
            }
            Err(why) => {
                let mut text = format!("Nothing was installed: {why}.\nWhat works here instead:");
                for line in alternatives(self.world, config) {
                    text.push_str(&format!("\n  {line}"));
                }
                bail!(text)
            }
        }
    }

    async fn capyctl(&mut self, config: &Config) -> Result<Capy> {
        let local = self.show(&self.world.places().local_keystone());
        match look_capyctl(self.world, config).await {
            CapyState::Ready(capy) => {
                self.there.push(format!("{} {} at {}", capy.program.name(), capy.version, self.show(&capy.path)));
                return Ok(capy);
            }
            CapyState::Missing => {
                self.say("");
                self.say(&format!("Keystone (formerly CapyCTL) is not installed. It is the program that runs model servers ({KEYSTONE_SITE})."));
            }
            CapyState::Old { path, version } => {
                self.say("");
                self.say(&format!("{} {version} at {} is older than {}, which the models need.", name_of(&path), self.show(&path), dotted(MIN_CAPYCTL)));
            }
            CapyState::Broken { path, said } => {
                self.say("");
                self.say(&format!("`{} --version` printed no version ({said}), so that {} cannot be used.", self.show(&path), name_of(&path)));
            }
        }
        self.say(&format!(
            "Keystone's installer comes from {INSTALLER_URL}. It puts the latest release in {local}, checked against the release's checksums, and adds a user service (keystone-standalone) that it does not start. About 20 MB."
        ));
        if !self.ask("Download and run Keystone's installer?", false).await {
            bail!("Keystone was not installed, and the rest needs it. {AGAIN}");
        }
        self.install_keystone().await?;
        match look_capyctl(self.world, config).await {
            CapyState::Ready(capy) => {
                self.done.push(format!("installed {} {} at {}", capy.program.name(), capy.version, self.show(&capy.path)));
                Ok(capy)
            }
            CapyState::Missing => bail!("Keystone's installer finished, but there is no Keystone at {local}. Look at what it printed above. {AGAIN}"),
            CapyState::Old { path, version } => {
                bail!("Keystone's installer finished, but {} is still version {version}. Remove that copy, or set `binary` under `[capyctl]` in config.toml to {local}. {AGAIN}", self.show(&path))
            }
            CapyState::Broken { path, said } => bail!("Keystone's installer finished, but `{} --version` printed no version ({said}). {AGAIN}", self.show(&path)),
        }
    }

    /// Download Keystone's installer to a file of this user's own, then run that file.
    /// A download is never fed to a shell as it arrives: one cut short would run half a script.
    async fn install_keystone(&mut self) -> Result<()> {
        let Some(curl) = self.world.find("curl") else {
            bail!("curl was not found, and Keystone's installer is downloaded with it. Install it with: sudo pacman -S curl. {AGAIN}");
        };
        let dir = self.world.places().scratch.clone();
        let script = private_dir(&dir)?.join("keystone-install.sh");
        let target = script.display().to_string();
        let fetched = self.world.run(&curl, &["-fsSL", "--proto", "=https", "--tlsv1.2", "-o", &target, INSTALLER_URL], Duration::from_secs(120)).await;
        let ran = if fetched.ok() { Some(self.world.show(Path::new("/bin/sh"), &[&target, "--systemd", "standalone"]).await) } else { None };
        let _ = std::fs::remove_dir_all(&dir);
        match ran {
            None => bail!("Downloading Keystone's installer from {INSTALLER_URL} failed: {}. Check the network. {AGAIN}", fetched.said()),
            Some(ran) if ran.ok() => Ok(()),
            Some(ran) => bail!("Keystone's installer failed ({}). What it printed above says why. {AGAIN}", ended(&ran)),
        }
    }

    async fn engine(&mut self, capy: &Capy) -> Result<()> {
        if engine_registered(self.world, capy).await {
            self.there.push(format!("the engine {ENGINE}"));
            return Ok(());
        }
        let (name, command) = (capy.program.name(), capy.program.command());
        self.say("");
        let built = self.world.places().llama_server();
        let found = if self.world.exists(&built) { Some(built) } else { self.world.find("llama-server").map(|path| self.world.resolve(&path)) };
        let server = match found {
            Some(path) => {
                self.say(&format!("{name} has no engine named {ENGINE}, the program that runs the model on the GPU. There is a llama-server at {}.", self.show(&path)));
                if self.ask(&format!("Register it with {name} as `{ENGINE}`? It has to be a build with CUDA."), true).await {
                    path
                } else {
                    self.build().await?
                }
            }
            None => {
                self.say(&format!("{name} has no engine named {ENGINE}, the program that runs the model on the GPU, and no llama-server was found."));
                self.build().await?
            }
        };
        let path = server.display().to_string();
        let ran = capy_run(self.world, capy, &["engine", "add", &path, "--name", ENGINE], Duration::from_secs(200)).await;
        // A profile left by an earlier attempt is the same result.
        if !ran.ok() && !ran.mentions("profile_exists") && !ran.mentions("already") {
            bail!("{name} did not register {} as `{ENGINE}` ({}). It said:\n{}\nFix that, or register another build with: {command} engine add <path to llama-server> --name {ENGINE}. {AGAIN}", self.show(&server), ended(&ran), ran.said());
        }
        self.done.push(format!("registered {} with {name} as the engine {ENGINE}", self.show(&server)));
        Ok(())
    }

    /// Build llama.cpp's `llama-server` with CUDA in Omakai's data directory.
    async fn build(&mut self) -> Result<PathBuf> {
        let source = self.world.places().llama_source();
        let server = self.world.places().llama_server();
        let missing = missing_build_tools(self.world);
        if !missing.is_empty() {
            let mut text = format!("Omakai can build llama.cpp {LLAMA_CPP_TAG}, but the build needs what this machine lacks, and Omakai installs no system packages:");
            for (what, install) in &missing {
                text.push_str(&format!("\n  {what}: {install}"));
            }
            bail!("{text}\n{AGAIN}");
        }
        self.say(&format!(
            "Omakai can build llama.cpp {LLAMA_CPP_TAG} with CUDA. It downloads the source from {LLAMA_CPP_REPO} into {}, takes 10 to 30 minutes and about 3 GB of disk. Ctrl-C stops it; a later run goes on from there.",
            self.show(&source)
        ));
        if !self.ask("Build llama.cpp now?", false).await {
            bail!("No engine was set up, and the model needs one. Register a llama-server you have with: {} engine add <path to llama-server> --name {ENGINE}. {AGAIN}", self.program.command());
        }
        let (Some(git), Some(cmake), Some(nvcc)) = (self.world.find("git"), self.world.find("cmake"), nvcc(self.world)) else {
            bail!("git, cmake or nvcc went missing while the build was starting. {AGAIN}");
        };
        let dir = source.display().to_string();
        if !self.world.exists(&source.join("CMakeLists.txt")) {
            self.say(&format!("Downloading the source of llama.cpp {LLAMA_CPP_TAG}."));
            let ran = self.world.show(&git, &["clone", "--branch", LLAMA_CPP_TAG, "--depth", "1", LLAMA_CPP_REPO, &dir]).await;
            if !ran.ok() {
                bail!("Downloading llama.cpp failed ({}). What git printed above says why. If {} is left half written, delete it. {AGAIN}", ended(&ran), self.show(&source));
            }
        }
        let head = self.world.run(&git, &["-C", &dir, "rev-parse", "HEAD"], Duration::from_secs(30)).await;
        if head.stdout.trim() != LLAMA_CPP_COMMIT {
            bail!(
                "The source in {} is not llama.cpp {LLAMA_CPP_TAG}: its commit is `{}`, not {LLAMA_CPP_COMMIT}. Nothing was built from it. Delete that directory. {AGAIN}",
                self.show(&source),
                head.stdout.trim()
            );
        }
        self.say("Building llama-server. This is the long part.");
        let build = source.join("build").display().to_string();
        let compiler = format!("-DCMAKE_CUDA_COMPILER={}", nvcc.display());
        // The switches of Keystone's own guide for this release. Without LLAMA_BUILD_IS_DEV=OFF
        // the binary reports a `-dev` version.
        let configure = self.world.show(&cmake, &["-S", &dir, "-B", &build, "-DGGML_CUDA=ON", "-DLLAMA_BUILD_IS_DEV=OFF", "-DCMAKE_BUILD_TYPE=Release", &compiler]).await;
        let jobs = self.world.jobs().max(1).to_string();
        let compiled = if configure.ok() { self.world.show(&cmake, &["--build", &build, "--config", "Release", "-j", &jobs, "--target", "llama-server"]).await } else { configure };
        if !compiled.ok() {
            bail!("Building llama.cpp failed ({}). What cmake printed above says why. The source and what was built so far stay in {}. {AGAIN}", ended(&compiled), self.show(&source));
        }
        if !self.world.exists(&server) {
            bail!("The build finished, but there is no {}. Delete {} and run `omakai model setup` again.", self.show(&server), self.show(&source));
        }
        self.done.push(format!("built llama.cpp {LLAMA_CPP_TAG} in {}", self.show(&source)));
        Ok(server)
    }

    async fn service(&mut self, capy: &Capy) -> Result<()> {
        let (name, command, unit) = (capy.program.name(), capy.program.command(), capy.program.unit());
        if server_answers(self.world, capy).await.is_ok() {
            self.there.push(format!("{name}'s server, which answers"));
            return Ok(());
        }
        self.say("");
        let by_hand = format!("start it yourself in another terminal with: {command} start standalone");
        let Some(systemctl) = self.world.find("systemctl") else {
            bail!("{name}'s server is not running, and systemctl was not found to run it as a service. To go on, {by_hand}. {AGAIN}");
        };
        if !unit_installed(self.world, &systemctl, unit).await {
            // The installer now brings Keystone, which does not take over CapyCTL's state:
            // it would be a second program beside this one, not its service.
            if capy.program == Program::Capyctl {
                bail!(
                    "CapyCTL's server is not running, and its user service ({unit}) is not installed. CapyCTL is now called Keystone, and its installer brings Keystone, which starts without CapyCTL's models. To go on with CapyCTL, {by_hand}. To set up Keystone instead, remove CapyCTL from this machine. {AGAIN}"
                );
            }
            self.say(&format!(
                "Keystone's server is not running, and its user service ({unit}) is not installed. Keystone's installer adds it, from {INSTALLER_URL}; it also brings Keystone to the latest release. About 20 MB."
            ));
            if !self.ask("Download and run Keystone's installer to add the service?", false).await {
                bail!("Keystone's server is not running. To go on without the service, {by_hand}. {AGAIN}");
            }
            self.install_keystone().await?;
            if !unit_installed(self.world, &systemctl, unit).await {
                bail!("Keystone's installer finished, but systemd does not know {unit}.service. Look at what it printed above, or {by_hand}. {AGAIN}");
            }
            self.done.push(format!("installed Keystone's user service ({unit})"));
        } else {
            self.say(&format!("{name}'s server is not running."));
        }
        // CapyCTL's service listens where Keystone's would, so Keystone cannot start beside it.
        let old = Program::Capyctl.unit();
        if capy.program == Program::Keystone && unit_active(self.world, &systemctl, old).await {
            self.say(&format!("CapyCTL's service ({old}) is running, and Keystone cannot start beside it: they listen on the same ports. Keystone does not take over CapyCTL's models."));
            if !self.ask(&format!("Stop CapyCTL's service and keep it from starting at login (systemctl --user disable --now {old})?"), true).await {
                bail!("Keystone's server was not started: CapyCTL's service holds its ports. Stop it with: systemctl --user disable --now {old}. {AGAIN}");
            }
            let stopped = self.world.run(&systemctl, &["--user", "disable", "--now", old], Duration::from_secs(120)).await;
            if !stopped.ok() {
                bail!("systemd did not stop {old} ({}). It said:\n{}\nStop it with: systemctl --user disable --now {old}. {AGAIN}", ended(&stopped), stopped.said());
            }
            self.done.push(format!("stopped CapyCTL's service ({old}) and kept it from starting at login"));
        }
        if !self.ask(&format!("Start it now and at every login (systemctl --user enable --now {unit})?"), true).await {
            bail!("{name}'s server was not started, and the model needs it. Start it with: systemctl --user enable --now {unit}. {AGAIN}");
        }
        let journal = format!("journalctl --user -u {unit} -n 50");
        let started = self.world.run(&systemctl, &["--user", "enable", "--now", unit], Duration::from_secs(60)).await;
        if !started.ok() {
            bail!("systemd did not start {unit} ({}). It said:\n{}\nSee why with: {journal}. {AGAIN}", ended(&started), started.said());
        }
        let mut waited = Duration::ZERO;
        let mut last;
        loop {
            match server_answers(self.world, capy).await {
                Ok(()) => break,
                Err(said) => last = said,
            }
            if waited >= SERVICE_WAIT {
                bail!("{name}'s service was started, but its server did not answer within {} seconds. `{command} list deployments` last said:\n{last}\nSee why with: {journal}. {AGAIN}", SERVICE_WAIT.as_secs());
            }
            self.world.pause(SERVICE_POLL).await;
            waited += SERVICE_POLL;
        }
        self.done.push(format!("started {name}'s service ({unit}), now and at every login"));
        Ok(())
    }

    /// Returns whether config.toml was changed, which the daemon only reads when it starts.
    fn settings(&mut self, config: &Config, capy: &Capy) -> Result<bool> {
        if let Some(text) = stale_settings(self.world, config, capy) {
            bail!("{text}. {AGAIN}");
        }
        let wanted = wanted_settings(self.world, config, capy);
        let file = self.world.places().config_file.clone();
        if wanted.is_empty() {
            if config.capyctl.api_key_file.is_none() {
                self.say(&format!(
                    "Note: no API key file of {} was found at {}. If its server asks for a key, name the file under `[capyctl]` as `api_key_file` in {}.",
                    capy.program.name(),
                    self.show(&self.world.places().credentials(capy.program)),
                    self.show(&file)
                ));
            }
            return Ok(false);
        }
        let lines: Vec<String> = wanted.iter().map(|(key, value)| format!("{key} = {}", toml::Value::String(value.clone()))).collect();
        match write_capyctl(&file, &wanted)? {
            Wrote::Nothing => Ok(false),
            Wrote::Keys(keys) => {
                self.say("");
                self.say(&format!("So that Omakai finds {} and its API key, {} now has under `[capyctl]`:", capy.program.name(), self.show(&file)));
                for line in lines.iter().filter(|line| keys.iter().any(|key| line.starts_with(key))) {
                    self.say(&format!("  {line}"));
                }
                self.done.push(format!("wrote `{}` under `[capyctl]` in {}", keys.join("` and `"), self.show(&file)));
                Ok(true)
            }
            Wrote::ByHand => bail!(
                "{} sets `capyctl` in a way Omakai does not edit, so it was left as it is. Add to it:\n  {}\nthen: omakai daemon restart. {AGAIN}",
                self.show(&file),
                lines.join("\n  ")
            ),
        }
    }

    async fn model(&mut self, pick: &LocalRecipe, settings_changed: bool) -> Result<String> {
        let name = &pick.info.name;
        self.say("");
        let running = match self.world.daemon().await {
            Daemon::Down => bail!("The Omakai daemon is not running, so the model {name} cannot be downloaded or started yet. Start it with: omakai daemon start. {AGAIN}"),
            Daemon::Up { model } => model,
        };
        if let Some(model) = running {
            self.say(&format!("A model is already running: {model}. Nothing more to set up."));
            if settings_changed {
                self.say("The daemon reads the new settings when it starts: omakai daemon restart");
            }
            if !model.starts_with(name.as_str()) {
                self.say(&format!("To use the one recommended for this machine instead: omakai model use {name}"));
            }
            return Ok(model);
        }
        if settings_changed {
            self.restart_daemon().await?;
        }
        let rows = self.world.models().await?;
        let Some(row) = recipe_row(&rows, name) else {
            bail!("The Omakai daemon does not list the recipe {name}. See what it lists with: omakai model");
        };
        if let Some(reason) = &row.unfit_reason {
            bail!("The Omakai daemon says {} does not fit this machine: it {reason}. See the others with: omakai model", row.name);
        }
        let question = if row.downloaded {
            self.say(&format!("The model {} is downloaded and not running.", row.name));
            format!("Start {} now?", row.name)
        } else {
            if self.world.find("hf").is_none() && self.world.find("uvx").is_none() {
                bail!("The model {} is downloaded with the Hugging Face command, which was not found. Install it with: sudo pacman -S uv. {AGAIN}", row.name);
            }
            let into = pick.check_path.as_deref().filter(|_| pick.info.name == row.name).and_then(Path::parent).map(|dir| format!(" into {}", self.show(dir))).unwrap_or_default();
            self.say(&format!("The model {} is not downloaded yet: {}{into}.", row.name, size(row.download_mib)));
            format!("Download {} now, then start it?", row.name)
        };
        if !self.ask(&question, row.downloaded).await {
            bail!("The model was not started. Do it later with: omakai model use {}", row.name);
        }
        let target = if row.name.contains(':') || row.provider.is_empty() { row.name.clone() } else { format!("{}:{}", row.provider, row.name) };
        let what = if row.downloaded { "started" } else { "downloaded and started" };
        let (name, downloaded) = (row.name.clone(), row.downloaded);
        let model = self.world.use_model(&target).await.map_err(|e| {
            let hint = if downloaded { "" } else { " A download that was cut short goes on where it stopped." };
            anyhow!("{e:#}\nThe model {name} is not running.{hint} {AGAIN}")
        })?;
        self.done.push(format!("{what} the model {name}"));
        Ok(model)
    }

    async fn restart_daemon(&mut self) -> Result<()> {
        let by_hand = "Restart it with: omakai daemon restart";
        let Some(systemctl) = self.world.find("systemctl") else {
            bail!("The Omakai daemon has to start again to read the new settings, and systemctl was not found. Restart omakaid by hand. {AGAIN}");
        };
        if !self.ask("Restart the Omakai daemon so that it reads the new settings (omakai daemon restart)? An answer in progress is stopped.", true).await {
            bail!("The Omakai daemon still runs with the old settings, so it cannot reach {}. {by_hand}. {AGAIN}", self.program.name());
        }
        let ran = self.world.run(&systemctl, &["--user", "restart", "omakai.service"], Duration::from_secs(60)).await;
        if !ran.ok() {
            bail!("systemd did not restart omakai.service ({}). It said:\n{}\n{by_hand}. {AGAIN}", ended(&ran), ran.said());
        }
        let mut waited = Duration::ZERO;
        while self.world.daemon().await == Daemon::Down {
            if waited >= DAEMON_WAIT {
                bail!("The Omakai daemon was restarted but does not answer. See why with: journalctl --user -u omakai.service -n 50. {AGAIN}");
            }
            self.world.pause(DAEMON_POLL).await;
            waited += DAEMON_POLL;
        }
        self.done.push("restarted the Omakai daemon".to_string());
        Ok(())
    }
}

/// How a program ended, in words.
fn ended(ran: &Ran) -> String {
    ran.code.map_or("it did not finish".to_string(), |code| format!("exit code {code}"))
}

/// A directory only this user can read, emptied of what an earlier run left.
fn private_dir(dir: &Path) -> Result<&Path> {
    use std::os::unix::fs::DirBuilderExt;
    let _ = std::fs::remove_dir_all(dir);
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    Ok(dir)
}

/// The whole setup, with the closing lines: what was done, what was there, what stopped it.
async fn set_up<W: World>(world: &mut W, yes: bool) -> Result<i32> {
    world.say("Setting up a local model. Each step looks first, and asks before it downloads, builds or starts anything.");
    let mut setup = Setup { world, yes, program: Program::Keystone, done: vec![], there: vec![] };
    let outcome = setup.run().await;
    let Setup { world, done, there, .. } = setup;
    world.say("");
    if !there.is_empty() {
        world.say(&format!("Already there: {}.", there.join("; ")));
    }
    if !done.is_empty() {
        world.say(&format!("Done now: {}.", done.join("; ")));
    }
    match outcome {
        Ok(model) => {
            world.say(&format!("Running model: {model}"));
            Ok(0)
        }
        Err(stopped) => {
            if done.is_empty() {
                world.say("Nothing was changed.");
            }
            Err(stopped)
        }
    }
}

async fn run_in<W: World>(world: &mut W, options: &Options, terminal: bool) -> Result<i32> {
    if options.check {
        return check(world).await;
    }
    // A question nobody can answer must not turn into a 20 GB download. `--yes` is the
    // one way to say so in advance.
    if !terminal && !options.yes {
        world.say("There is no terminal to ask in, so nothing is changed: this is what `omakai model setup --check` shows. To set up without questions: omakai model setup --yes");
        return check(world).await;
    }
    set_up(world, options.yes).await
}

pub async fn run(options: Options) -> Result<i32> {
    let mut world = Real::new();
    let terminal = std::io::stdin().is_terminal();
    // One place for Ctrl-C: the step in progress is dropped, which ends a program it was
    // waiting for, and what is already on disk is found by the next run.
    tokio::select! {
        outcome = run_in(&mut world, &options, terminal) => outcome,
        _ = tokio::signal::ctrl_c() => {
            say("");
            Err(anyhow!("Stopped. What was finished stays; run `omakai model setup` again to go on."))
        }
    }
}

// ---- the real machine ----

struct Real {
    places: Places,
}

impl Real {
    fn new() -> Self {
        Self { places: Places { home: paths::home_dir(), data: paths::data_dir(), config_file: Config::path(), scratch: paths::runtime_dir().join("model-setup") } }
    }

    async fn status() -> Result<omakai_proto::Status> {
        let reply = Client::connect().await?.call(Call::Status).await?;
        let Reply::Status { status } = reply else { return Err(unexpected(&reply)) };
        Ok(status)
    }
}

impl World for Real {
    fn places(&self) -> &Places {
        &self.places
    }

    fn find(&self, name: &str) -> Option<PathBuf> {
        find_in_path(name)
    }

    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn resolve(&self, path: &Path) -> PathBuf {
        std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    }

    fn jobs(&self) -> usize {
        std::thread::available_parallelism().map_or(2, std::num::NonZero::get)
    }

    async fn machine(&mut self) -> Machine {
        use omakai_model::recipe::discover;
        let hardware = omakai_model::Hardware::detect().await;
        let extra = Config::load_from(&self.places.config_file).map(|config| config.model.recipe_dirs).unwrap_or_default();
        let recipes = discover(&omakai_model::Dirs::from_env(), &extra).into_iter().map(|recipe| LocalRecipe { info: recipe.info(&hardware, false), check_path: recipe.check_path }).collect();
        Machine { gpu_mib: hardware.gpu_mib, ram_mib: hardware.ram_mib, recipes }
    }

    async fn run(&mut self, program: &Path, args: &[&str], timeout: Duration) -> Ran {
        let output = tokio::process::Command::new(program).args(args).stdin(std::process::Stdio::null()).kill_on_drop(true).output();
        match tokio::time::timeout(timeout, output).await {
            Ok(Ok(out)) => Ran { code: out.status.code(), stdout: String::from_utf8_lossy(&out.stdout).into_owned(), stderr: String::from_utf8_lossy(&out.stderr).into_owned() },
            Ok(Err(e)) => Ran { stderr: format!("{} could not be started: {e}", program.display()), ..Ran::default() },
            Err(_) => Ran { stderr: format!("{} did not answer within {} seconds", program.display(), timeout.as_secs()), ..Ran::default() },
        }
    }

    async fn show(&mut self, program: &Path, args: &[&str]) -> Ran {
        let _ = std::io::stdout().flush();
        match tokio::process::Command::new(program).args(args).stdin(std::process::Stdio::null()).kill_on_drop(true).status().await {
            Ok(status) => Ran { code: status.code(), ..Ran::default() },
            Err(e) => Ran { stderr: format!("{} could not be started: {e}", program.display()), ..Ran::default() },
        }
    }

    fn say(&mut self, line: &str) {
        say(line);
    }

    async fn ask(&mut self, question: &str, default: bool) -> bool {
        let mut stdout = std::io::stdout().lock();
        let _ = write!(stdout, "{question} {} ", if default { "[Y/n]" } else { "[y/N]" }).and_then(|()| stdout.flush());
        drop(stdout);
        let line = tokio::task::spawn_blocking(|| {
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).map(|read| (read, line))
        })
        .await;
        match line {
            // The end of the input is nobody answering, which is never a yes.
            Ok(Ok((read, line))) if read > 0 => match line.trim().to_ascii_lowercase().as_str() {
                "" => default,
                "y" | "yes" => true,
                _ => false,
            },
            _ => false,
        }
    }

    async fn pause(&mut self, time: Duration) {
        tokio::time::sleep(time).await;
    }

    async fn daemon(&mut self) -> Daemon {
        match Self::status().await {
            Err(_) => Daemon::Down,
            Ok(status) => Daemon::Up {
                model: match (&status.model, &status.asleep) {
                    (Some(model), _) if status.state != State::ModelDown => Some(render::model(model)),
                    (None, Some(asleep)) => Some(format!("{asleep} (asleep; it loads when you ask)")),
                    _ => None,
                },
            },
        }
    }

    async fn models(&mut self) -> Result<Vec<RecipeInfo>> {
        let reply = Client::connect().await?.call(Call::ModelList).await?;
        let Reply::Models { models } = reply else { return Err(unexpected(&reply)) };
        Ok(models)
    }

    async fn use_model(&mut self, name: &str) -> Result<String> {
        let mut client = Client::connect().await?;
        let reply = client
            .call_with(Call::ModelUse { name: name.to_string(), download_ok: None, engine_ok: None }, |event| {
                if let Event::Progress { stage, message } = event {
                    say(&format!("{stage}: {message}"));
                }
            })
            .await?;
        let Reply::Model { model } = reply else { return Err(unexpected(&reply)) };
        Ok(render::model(&model))
    }
}

#[cfg(test)]
mod tests;
