//! The setup against a machine that is only described: which programs are on `PATH`,
//! which files exist, what each command answers. No program is started and the clock
//! does not run.

use super::*;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const RECIPE: &str = "qwen-8gib";
const RUNNING: &str = "qwen-8gib (32k context, local)";

struct Sim {
    places: Places,
    _dir: tempfile::TempDir,
    /// Programs on `PATH`, by name.
    path: BTreeMap<String, PathBuf>,
    files: BTreeSet<PathBuf>,
    machine: Machine,
    /// The version each Keystone or CapyCTL binary reports, and the one the installer brings.
    versions: BTreeMap<PathBuf, String>,
    release: &'static str,
    engines: Vec<String>,
    /// The user units systemd knows, and those running.
    units: BTreeSet<String>,
    active: BTreeSet<String>,
    server: bool,
    /// How many times the server is asked after its service starts before it answers.
    slow_by: u32,
    never_answers: bool,
    head: String,
    daemon: Daemon,
    daemon_after_restart: Option<Daemon>,
    rows: Vec<RecipeInfo>,
    /// Steps that fail: `curl`, `installer`, `clone`, `configure`, `build`, `enable`, `add`, `use`.
    fail: BTreeSet<&'static str>,
    answers: VecDeque<bool>,
    ran: Vec<String>,
    said: Vec<String>,
    asked: Vec<(String, bool)>,
    paused: Duration,
    used: Vec<String>,
}

fn recipe(downloaded: bool) -> RecipeInfo {
    RecipeInfo {
        name: RECIPE.into(),
        gpu_mib: Some(7168),
        ram_mib: Some(20480),
        download_mib: Some(20285),
        downloaded,
        source: "shipped".into(),
        provider: "capyctl".into(),
        recommended: true,
        ..Default::default()
    }
}

fn ok(stdout: &str) -> Ran {
    Ran { code: Some(0), stdout: stdout.into(), stderr: String::new() }
}

fn failed(code: i32, stderr: &str) -> Ran {
    Ran { code: Some(code), stdout: String::new(), stderr: stderr.into() }
}

impl Sim {
    /// A machine with a GPU, the tools to build with and a running daemon, and neither Keystone nor CapyCTL.
    fn fresh() -> Sim {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let places = Places { home: root.join("home"), data: root.join("data"), config_file: root.join("config/config.toml"), scratch: root.join("scratch") };
        let path = ["curl", "systemctl", "git", "cmake", "c++", "make", "nvcc", "hf"].iter().map(|name| (name.to_string(), PathBuf::from("/usr/bin").join(name))).collect();
        let check_path = places.home.join("models/Qwen/part-2.gguf");
        Sim {
            machine: Machine { gpu_mib: Some(8192), ram_mib: Some(32000), recipes: vec![LocalRecipe { info: recipe(false), check_path: Some(check_path) }] },
            places,
            _dir: dir,
            path,
            files: BTreeSet::new(),
            versions: BTreeMap::new(),
            release: "0.5.0",
            engines: vec![],
            units: BTreeSet::new(),
            active: BTreeSet::new(),
            server: false,
            slow_by: 0,
            never_answers: false,
            head: LLAMA_CPP_COMMIT.into(),
            daemon: Daemon::Up { model: None },
            daemon_after_restart: None,
            rows: vec![recipe(false)],
            fail: BTreeSet::new(),
            answers: VecDeque::new(),
            ran: vec![],
            said: vec![],
            asked: vec![],
            paused: Duration::ZERO,
            used: vec![],
        }
    }

    /// The same machine after an earlier setup, from before the rename: CapyCTL on `PATH`,
    /// the engine, its service, the settings.
    fn ready() -> Sim {
        let mut sim = Sim::fresh();
        sim.have_capyctl("/usr/bin/capyctl", "0.3.2");
        sim.engines.push(ENGINE.into());
        sim.units.insert("capyctl-standalone".into());
        sim.active.insert("capyctl-standalone".into());
        sim.server = true;
        let credentials = sim.places.credentials(Program::Capyctl);
        sim.write_config(&format!("[capyctl]\napi_key_file = {}\n", toml::Value::String(credentials.display().to_string())));
        sim.files.insert(credentials);
        sim
    }

    /// The same after a setup with Keystone, where its installer puts it.
    fn ready_keystone() -> Sim {
        let mut sim = Sim::fresh();
        sim.have_keystone("0.5.0");
        sim.engines.push(ENGINE.into());
        sim.units.insert("keystone-standalone".into());
        sim.active.insert("keystone-standalone".into());
        sim.server = true;
        let credentials = sim.places.credentials(Program::Keystone);
        sim.write_config(&format!("[capyctl]\napi_key_file = {}\n", toml::Value::String(credentials.display().to_string())));
        sim.files.insert(credentials);
        sim
    }

    fn have_capyctl(&mut self, path: &str, version: &str) {
        self.path.insert("capyctl".into(), path.into());
        self.files.insert(path.into());
        self.versions.insert(path.into(), version.into());
    }

    /// Keystone in `~/.local/bin`, as its installer leaves it: not on `PATH`.
    fn have_keystone(&mut self, version: &str) {
        let local = self.places.local_keystone();
        self.files.insert(local.clone());
        self.versions.insert(local, version.into());
    }

    fn write_config(&self, text: &str) {
        std::fs::create_dir_all(self.places.config_file.parent().unwrap()).unwrap();
        std::fs::write(&self.places.config_file, text).unwrap();
    }

    fn config(&self) -> Config {
        Config::load_from(&self.places.config_file).unwrap()
    }

    fn answer(mut self, answers: &[bool]) -> Sim {
        self.answers = answers.iter().copied().collect();
        self
    }

    fn failing(mut self, step: &'static str) -> Sim {
        self.fail.insert(step);
        self
    }

    fn command(&mut self, program: &Path, args: &[&str]) -> Ran {
        let name = program.file_name().unwrap().to_string_lossy().to_string();
        self.ran.push(format!("{name} {}", args.join(" ")));
        // Keystone and CapyCTL answer the same commands.
        let kind = if name == "keystone" || name == "capyctl" { "program" } else { name.as_str() };
        match (kind, args) {
            ("program", ["--version"]) => ok(&format!("{name} {}\n", self.versions[program])),
            // The host's own listing, and the server's: asked second, when the first names no engine.
            ("program", ["engine", "list", "--json"]) | ("program", ["list", "engines", "--json"]) => {
                let rows: Vec<String> = self.engines.iter().map(|name| format!(r#"{{"name":"{name}","engine":"llamacpp"}}"#)).collect();
                ok(&format!("[{}]", rows.join(",")))
            }
            ("program", ["engine", "add", server, "--name", name]) => {
                assert!(self.files.contains(Path::new(server)), "registered a llama-server that is not there: {server}");
                if self.fail.contains("add") {
                    return failed(2, "error: engine_unsupported: /etc/llama.cpp/config.ini exists");
                }
                self.engines.push((*name).to_string());
                ok("Registered llamacpp")
            }
            ("program", ["list", "deployments", "--json"]) => {
                if self.server && self.slow_by == 0 {
                    ok("[]")
                } else {
                    self.slow_by = self.slow_by.saturating_sub(1);
                    failed(1, r#"{"error":{"code":"management_unavailable"}}"#)
                }
            }
            ("curl", [.., "-o", target, url]) => {
                assert_eq!(*url, INSTALLER_URL);
                if self.fail.contains("curl") {
                    return failed(6, "curl: (6) Could not resolve host");
                }
                std::fs::write(target, "#!/bin/sh\n").unwrap();
                ok("")
            }
            ("sh", [script, "--systemd", "standalone"]) => {
                assert!(Path::new(script).is_file(), "the installer was run before it was downloaded");
                if self.fail.contains("installer") {
                    return failed(1, "");
                }
                // As Keystone's installer does: the binary in ~/.local/bin and a unit, not started.
                let local = self.places.local_keystone();
                self.files.insert(local.clone());
                self.versions.insert(local, self.release.into());
                self.units.insert("keystone-standalone".into());
                ok("")
            }
            ("systemctl", ["--user", "cat", unit]) => if self.units.contains(unit.trim_end_matches(".service")) { ok("") } else { failed(1, "No files found") },
            ("systemctl", ["--user", "is-active", "--quiet", unit]) => if self.active.contains(unit.trim_end_matches(".service")) { ok("") } else { failed(3, "") },
            ("systemctl", ["--user", "disable", "--now", unit]) => {
                self.active.remove(*unit);
                ok("")
            }
            ("systemctl", ["--user", "enable", "--now", unit]) => {
                assert!(self.units.contains(*unit), "enabled a unit systemd does not know: {unit}");
                if self.fail.contains("enable") {
                    return failed(1, "Failed to enable unit");
                }
                // Two standalone roles cannot listen on the same ports.
                if self.active.iter().any(|other| other != unit) {
                    return failed(1, "Address already in use");
                }
                // As Keystone does: the standalone role refuses to start with no engine.
                self.server = !self.never_answers && !self.engines.is_empty();
                if self.server {
                    self.active.insert((*unit).to_string());
                    // Its first start writes the API key.
                    let program = if *unit == "capyctl-standalone" { Program::Capyctl } else { Program::Keystone };
                    self.files.insert(self.places.credentials(program));
                }
                ok("")
            }
            ("systemctl", ["--user", "restart", "omakai.service"]) => {
                if let Some(after) = self.daemon_after_restart.take() {
                    self.daemon = after;
                }
                ok("")
            }
            ("git", ["clone", "--branch", tag, "--depth", "1", repo, dir]) => {
                assert_eq!((*tag, *repo), (LLAMA_CPP_TAG, LLAMA_CPP_REPO));
                if self.fail.contains("clone") {
                    return failed(128, "");
                }
                self.files.insert(Path::new(dir).join("CMakeLists.txt"));
                ok("")
            }
            ("git", ["-C", _, "rev-parse", "HEAD"]) => ok(&format!("{}\n", self.head)),
            ("cmake", ["-S", ..]) => if self.fail.contains("configure") { failed(1, "") } else { ok("") },
            ("cmake", ["--build", ..]) => {
                if self.fail.contains("build") {
                    return failed(2, "");
                }
                self.files.insert(self.places.llama_server());
                ok("")
            }
            _ => panic!("the setup ran a command the test does not expect: {}", self.ran.last().unwrap()),
        }
    }

    /// The commands that change the machine, in the order they ran.
    fn changes(&self) -> Vec<&str> {
        let looks = [
            "capyctl --version",
            "capyctl engine list",
            "capyctl list deployments",
            "keystone --version",
            "keystone engine list",
            "keystone list deployments",
            "systemctl --user cat",
            "systemctl --user is-active",
            "git -C",
        ];
        self.ran.iter().map(String::as_str).filter(|line| !looks.iter().any(|look| line.starts_with(look))).collect()
    }

    fn text(&self) -> String {
        self.said.join("\n")
    }

    async fn set_up(&mut self) -> Result<i32> {
        run_in(self, &Options { yes: false, check: false }, true).await
    }

    async fn stopped(&mut self) -> String {
        format!("{:#}", self.set_up().await.unwrap_err())
    }
}

impl World for Sim {
    fn places(&self) -> &Places {
        &self.places
    }
    fn find(&self, name: &str) -> Option<PathBuf> {
        self.path.get(name).cloned()
    }
    fn exists(&self, path: &Path) -> bool {
        self.files.contains(path)
    }
    fn resolve(&self, path: &Path) -> PathBuf {
        path.to_path_buf()
    }
    fn jobs(&self) -> usize {
        8
    }
    async fn machine(&mut self) -> Machine {
        self.machine.clone()
    }
    async fn run(&mut self, program: &Path, args: &[&str], _timeout: Duration) -> Ran {
        self.command(program, args)
    }
    async fn show(&mut self, program: &Path, args: &[&str]) -> Ran {
        self.command(program, args)
    }
    fn say(&mut self, line: &str) {
        self.said.push(line.to_string());
    }
    async fn ask(&mut self, question: &str, default: bool) -> bool {
        // An empty answer, as from someone who only presses Enter.
        let answer = self.answers.pop_front().unwrap_or(default);
        self.asked.push((question.to_string(), default));
        self.said.push(format!("{question} {} {}", if default { "[Y/n]" } else { "[y/N]" }, if answer { "y" } else { "n" }));
        answer
    }
    async fn pause(&mut self, time: Duration) {
        self.paused += time;
    }
    async fn daemon(&mut self) -> Daemon {
        self.daemon.clone()
    }
    async fn models(&mut self) -> Result<Vec<RecipeInfo>> {
        Ok(self.rows.clone())
    }
    async fn use_model(&mut self, name: &str) -> Result<String> {
        self.used.push(name.to_string());
        if self.fail.contains("use") {
            bail!("Downloading the model for {RECIPE} failed.");
        }
        self.said.push("download: Downloading the model.".into());
        self.daemon = Daemon::Up { model: Some(RUNNING.into()) };
        Ok(RUNNING.into())
    }
}

#[tokio::test]
async fn a_fresh_machine_is_set_up_in_one_run_and_every_step_asks_first() {
    let mut sim = Sim::fresh().answer(&[true, true, true, true, true]);
    assert_eq!(sim.set_up().await.unwrap(), 0);

    let home = sim.places.home.display().to_string();
    let data = sim.places.data.display().to_string();
    let config = sim.places.config_file.display().to_string();
    let transcript = sim.text().replace(&config, "<config.toml>").replace(&data, "<data>").replace(&home, "<home>");
    assert_eq!(
        transcript,
        "\
Setting up a local model. Each step looks first, and asks before it downloads, builds or starts anything.
This machine: NVIDIA GPU with 8192 MiB, 32000 MiB of RAM. The model for it is qwen-8gib.

Keystone (formerly CapyCTL) is not installed. It is the program that runs model servers (https://github.com/shardiolabs/keystone).
Keystone's installer comes from https://labs.shardio.ai/keystone/install.sh. It puts the latest release in ~/.local/bin/keystone, checked against the release's checksums, and adds a user service (keystone-standalone) that it does not start. About 20 MB.
Download and run Keystone's installer? [y/N] y

Keystone has no engine named llamacpp, the program that runs the model on the GPU, and no llama-server was found.
Omakai can build llama.cpp v1.1.0 with CUDA. It downloads the source from https://github.com/ggml-org/llama.cpp into <data>/llama.cpp/v1.1.0, takes 10 to 30 minutes and about 3 GB of disk. Ctrl-C stops it; a later run goes on from there.
Build llama.cpp now? [y/N] y
Downloading the source of llama.cpp v1.1.0.
Building llama-server. This is the long part.

Keystone's server is not running.
Start it now and at every login (systemctl --user enable --now keystone-standalone)? [Y/n] y

So that Omakai finds Keystone and its API key, <config.toml> now has under `[capyctl]`:
  api_key_file = \"<home>/.local/state/keystone/identity/credentials\"

Restart the Omakai daemon so that it reads the new settings (omakai daemon restart)? An answer in progress is stopped. [Y/n] y
The model qwen-8gib is not downloaded yet: about 20 GB into ~/models/Qwen.
Download qwen-8gib now, then start it? [y/N] y
download: Downloading the model.

Done now: installed Keystone 0.5.0 at ~/.local/bin/keystone; built llama.cpp v1.1.0 in <data>/llama.cpp/v1.1.0; registered <data>/llama.cpp/v1.1.0/build/bin/llama-server with Keystone as the engine llamacpp; started Keystone's service (keystone-standalone), now and at every login; wrote `api_key_file` under `[capyctl]` in <config.toml>; restarted the Omakai daemon; downloaded and started the model qwen-8gib.
Running model: qwen-8gib (32k context, local)"
    );

    // Downloads and the build default to no; starting what is already on the machine to yes.
    let defaults: Vec<bool> = sim.asked.iter().map(|(_, default)| *default).collect();
    assert_eq!(defaults, [false, false, true, true, false]);

    // The installer is a file by the time a shell reads it, the engine is registered
    // before the service starts, and nothing ran as root.
    let source = format!("{data}/llama.cpp/v1.1.0");
    let changes = sim.changes().join("\n").replace(&sim.places.scratch.display().to_string(), "<scratch>");
    assert_eq!(
        changes,
        format!(
            "\
curl -fsSL --proto =https --tlsv1.2 -o <scratch>/keystone-install.sh https://labs.shardio.ai/keystone/install.sh
sh <scratch>/keystone-install.sh --systemd standalone
git clone --branch v1.1.0 --depth 1 https://github.com/ggml-org/llama.cpp {source}
cmake -S {source} -B {source}/build -DGGML_CUDA=ON -DLLAMA_BUILD_IS_DEV=OFF -DCMAKE_BUILD_TYPE=Release -DCMAKE_CUDA_COMPILER=/usr/bin/nvcc
cmake --build {source}/build --config Release -j 8 --target llama-server
keystone engine add {source}/build/bin/llama-server --name llamacpp
systemctl --user enable --now keystone-standalone
systemctl --user restart omakai.service"
        )
    );
    assert!(!sim.ran.iter().any(|line| line.contains("sudo") || line.contains("pacman")));
    assert_eq!(sim.used, ["capyctl:qwen-8gib"]);
    assert!(!sim.places.scratch.exists(), "the downloaded installer is removed");
    // The daemon looks in ~/.local/bin itself, so the binary needs no setting.
    assert_eq!(sim.config().capyctl.binary, "keystone");
    assert_eq!(sim.config().capyctl.api_key_file, Some(sim.places.credentials(Program::Keystone)));
}

#[tokio::test]
async fn the_api_key_file_of_a_standalone_capyctl_is_written_into_the_settings() {
    // CapyCTL writes its credentials on its first start; the daemon needs the file named.
    let mut sim = Sim::ready();
    sim.write_config("[agent]\nmax_steps = 9\n");
    sim.rows = vec![recipe(true)];
    assert_eq!(sim.set_up().await.unwrap(), 0);
    let config = sim.config();
    assert_eq!(config.capyctl.api_key_file, Some(sim.places.credentials(Program::Capyctl)));
    assert_eq!((config.capyctl.binary.as_str(), config.agent.max_steps), ("keystone", 9));
    // The file is named, never read: the key itself is not for this command to see.
    assert!(sim.text().contains("api_key_file = ") && sim.text().contains("identity/credentials"));
    assert_eq!(sim.changes(), ["systemctl --user restart omakai.service"]);
}

#[tokio::test]
async fn a_machine_that_is_set_up_is_asked_only_about_the_model() {
    let mut sim = Sim::ready();
    assert_eq!(sim.stopped().await, "The model was not started. Do it later with: omakai model use qwen-8gib");
    assert!(sim.changes().is_empty(), "{:?}", sim.changes());
    assert_eq!(sim.asked, [("Download qwen-8gib now, then start it?".to_string(), false)]);
    assert!(sim.text().contains("Already there: CapyCTL 0.3.2 at /usr/bin/capyctl; the engine llamacpp; CapyCTL's server, which answers.\nNothing was changed."), "{}", sim.text());

    // A model that is downloaded is only started, and that defaults to yes.
    let mut sim = Sim::ready();
    sim.rows = vec![recipe(true)];
    assert_eq!(sim.set_up().await.unwrap(), 0);
    assert_eq!(sim.asked, [("Start qwen-8gib now?".to_string(), true)]);
    assert!(sim.text().ends_with("Done now: started the model qwen-8gib.\nRunning model: qwen-8gib (32k context, local)"), "{}", sim.text());
}

#[tokio::test]
async fn a_running_model_is_said_and_nothing_is_offered() {
    let mut sim = Sim::ready();
    sim.daemon = Daemon::Up { model: Some("desk (128k context, remote)".into()) };
    assert_eq!(sim.set_up().await.unwrap(), 0);
    assert!(sim.asked.is_empty() && sim.used.is_empty() && sim.changes().is_empty());
    let text = sim.text();
    assert!(text.contains("A model is already running: desk (128k context, remote). Nothing more to set up."), "{text}");
    assert!(text.contains("To use the one recommended for this machine instead: omakai model use qwen-8gib"), "{text}");
    assert!(text.ends_with("Running model: desk (128k context, remote)"), "{text}");
}

#[tokio::test]
async fn a_machine_no_recipe_fits_is_told_what_works_instead_and_nothing_is_installed() {
    type Change = fn(&mut Sim);
    let cases: [(Change, &str); 3] = [
        (|sim| sim.machine.gpu_mib = None, "no NVIDIA GPU was found (nvidia-smi did not answer)"),
        (
            |sim| {
                sim.machine.gpu_mib = Some(4096);
                sim.machine.recipes[0].info.unfit_reason = Some("needs 7168 MiB of GPU memory, this machine has 4096 MiB".into());
            },
            "qwen-8gib needs 7168 MiB of GPU memory, this machine has 4096 MiB",
        ),
        (|sim| sim.machine.recipes.clear(), "none of the model recipes that ship with Omakai was found"),
    ];
    for (change, why) in cases {
        let mut sim = Sim::fresh().answer(&[true; 6]);
        sim.path.insert("omarchy-models".into(), "/usr/bin/omarchy-models".into());
        change(&mut sim);
        let stopped = sim.stopped().await;
        assert!(stopped.starts_with("Nothing was installed: ") && stopped.contains(why), "{stopped}");
        assert!(stopped.contains("`omarchy models`") && stopped.contains("omakai model endpoint add <name> <url> --model <id>"), "{stopped}");
        assert!(sim.ran.is_empty() && sim.asked.is_empty(), "{:?}", sim.ran);
    }
    // Omarchy's models are named only where that command exists. A recipe marked
    // optional is never the one set up.
    let mut sim = Sim::fresh();
    sim.machine.recipes[0].info.optional = true;
    let stopped = sim.stopped().await;
    assert!(!stopped.contains("omarchy models") && stopped.contains("omakai model endpoint add"), "{stopped}");
}

#[tokio::test]
async fn an_empty_answer_installs_nothing() {
    // Enter at every question: the first one is a download, and its default is no.
    let mut sim = Sim::fresh();
    let stopped = sim.stopped().await;
    assert!(stopped.starts_with("Keystone was not installed, and the rest needs it.") && stopped.contains("omakai model setup"), "{stopped}");
    assert!(sim.changes().is_empty(), "{:?}", sim.changes());
    assert!(sim.text().ends_with("Nothing was changed."));

    // The same at the build, after CapyCTL is there.
    let mut sim = Sim::fresh();
    sim.have_capyctl("/usr/bin/capyctl", "0.3.2");
    let stopped = sim.stopped().await;
    assert!(stopped.starts_with("No engine was set up") && stopped.contains("capyctl engine add <path to llama-server> --name llamacpp"), "{stopped}");
    assert!(sim.changes().is_empty(), "{:?}", sim.changes());
}

#[tokio::test]
async fn an_older_capyctl_is_offered_the_same_install_and_the_new_copy_is_used() {
    let mut sim = Sim::fresh().answer(&[true, true, true, true, true]);
    sim.have_capyctl("/usr/bin/capyctl", "0.2.2");
    assert_eq!(sim.set_up().await.unwrap(), 0);
    let text = sim.text();
    assert!(text.contains("CapyCTL 0.2.2 at /usr/bin/capyctl is older than 0.2.3, which the models need."), "{text}");
    assert!(text.contains("installed Keystone 0.5.0 at ~/.local/bin/keystone"), "{text}");
    // The daemon looks for Keystone before CapyCTL, so the old one on PATH needs no setting.
    assert_eq!(sim.config().capyctl.binary, "keystone");
    assert!(sim.changes().contains(&"systemctl --user enable --now keystone-standalone"), "{:?}", sim.changes());

    // An installer that changes nothing leaves the old one, and that is said.
    let mut sim = Sim::fresh().answer(&[true]);
    sim.have_capyctl("/usr/bin/capyctl", "0.2.2");
    sim.release = "0.2.2";
    let stopped = sim.stopped().await;
    assert!(stopped.contains("is still version 0.2.2"), "{stopped}");
}

#[tokio::test]
async fn a_download_or_an_installer_that_fails_stops_there_and_says_so() {
    let mut sim = Sim::fresh().answer(&[true]).failing("curl");
    let stopped = sim.stopped().await;
    assert!(stopped.starts_with("Downloading Keystone's installer from https://labs.shardio.ai/keystone/install.sh failed: curl: (6) Could not resolve host."), "{stopped}");
    assert!(!sim.ran.iter().any(|line| line.starts_with("sh ")), "nothing is run when the download failed");

    let mut sim = Sim::fresh().answer(&[true]).failing("installer");
    let stopped = sim.stopped().await;
    assert!(stopped.starts_with("Keystone's installer failed (exit code 1).") && stopped.contains("run `omakai model setup` again"), "{stopped}");
    assert_eq!(sim.changes().len(), 2);
    assert!(!sim.places.scratch.exists());

    let mut sim = Sim::fresh().answer(&[true]);
    sim.path.remove("curl");
    assert!(sim.stopped().await.contains("sudo pacman -S curl"));
    assert!(sim.changes().is_empty());
}

#[tokio::test]
async fn a_llama_server_that_is_there_is_registered_instead_of_built() {
    let mut sim = Sim::fresh().answer(&[true, true, true, true]);
    sim.have_capyctl("/usr/bin/capyctl", "0.3.2");
    sim.units.insert("capyctl-standalone".into());
    sim.path.insert("llama-server".into(), "/opt/llama/bin/llama-server".into());
    sim.files.insert("/opt/llama/bin/llama-server".into());
    assert_eq!(sim.set_up().await.unwrap(), 0);
    assert_eq!(sim.asked[0], ("Register it with CapyCTL as `llamacpp`? It has to be a build with CUDA.".to_string(), true));
    assert_eq!(sim.changes()[0], "capyctl engine add /opt/llama/bin/llama-server --name llamacpp");
    assert!(!sim.ran.iter().any(|line| line.starts_with("git") || line.starts_with("cmake")));

    // One an earlier run built is found without being on PATH, and wins over another.
    let mut sim = Sim::fresh().answer(&[true, true, true, true]);
    sim.have_capyctl("/usr/bin/capyctl", "0.3.2");
    sim.units.insert("capyctl-standalone".into());
    sim.path.insert("llama-server".into(), "/opt/llama/bin/llama-server".into());
    sim.files.insert(sim.places.llama_server());
    assert_eq!(sim.set_up().await.unwrap(), 0);
    assert_eq!(sim.changes()[0], format!("capyctl engine add {} --name llamacpp", sim.places.llama_server().display()));

    // CapyCTL refusing it is shown with what it said.
    let mut sim = Sim::fresh().answer(&[true]).failing("add");
    sim.have_capyctl("/usr/bin/capyctl", "0.3.2");
    sim.path.insert("llama-server".into(), "/opt/llama/bin/llama-server".into());
    sim.files.insert("/opt/llama/bin/llama-server".into());
    let stopped = sim.stopped().await;
    assert!(stopped.contains("did not register /opt/llama/bin/llama-server as `llamacpp` (exit code 2)") && stopped.contains("/etc/llama.cpp/config.ini exists"), "{stopped}");
}

#[tokio::test]
async fn a_missing_build_tool_is_named_with_its_package_and_nothing_is_installed() {
    let mut sim = Sim::fresh().answer(&[true; 6]);
    sim.have_capyctl("/usr/bin/capyctl", "0.3.2");
    for tool in ["cmake", "nvcc", "c++", "make"] {
        sim.path.remove(tool);
    }
    let stopped = sim.stopped().await;
    for line in ["cmake: sudo pacman -S cmake", "a C++ compiler: sudo pacman -S gcc", "make: sudo pacman -S make", "the CUDA toolkit (nvcc): sudo pacman -S cuda"] {
        assert!(stopped.contains(line), "{stopped}");
    }
    assert!(!stopped.contains("pacman -S git") && stopped.contains("Omakai installs no system packages"), "{stopped}");
    assert!(sim.changes().is_empty() && sim.asked.is_empty(), "{:?}", sim.changes());

    // The CUDA compiler of Arch's package is found where it is installed, off PATH.
    let mut sim = Sim::fresh().answer(&[true; 6]);
    sim.have_capyctl("/usr/bin/capyctl", "0.3.2");
    sim.units.insert("capyctl-standalone".into());
    sim.path.remove("nvcc");
    sim.files.insert("/opt/cuda/bin/nvcc".into());
    assert_eq!(sim.set_up().await.unwrap(), 0);
    assert!(sim.ran.iter().any(|line| line.ends_with("-DCMAKE_CUDA_COMPILER=/opt/cuda/bin/nvcc")), "{:?}", sim.ran);
}

#[tokio::test]
async fn a_build_that_fails_keeps_what_it_has_and_registers_nothing() {
    for (step, said) in [("clone", "Downloading llama.cpp failed (exit code 128)."), ("configure", "Building llama.cpp failed (exit code 1)."), ("build", "Building llama.cpp failed (exit code 2).")] {
        let mut sim = Sim::fresh().answer(&[true]).failing(step);
        sim.have_capyctl("/usr/bin/capyctl", "0.3.2");
        let stopped = sim.stopped().await;
        assert!(stopped.starts_with(said) && stopped.contains("run `omakai model setup` again"), "{stopped}");
        assert!(sim.engines.is_empty() && !sim.ran.iter().any(|line| line.contains("engine add")));
    }

    // The next run finds the source and does not download it again.
    let mut sim = Sim::fresh().answer(&[true, true, true, true]);
    sim.have_capyctl("/usr/bin/capyctl", "0.3.2");
    sim.units.insert("capyctl-standalone".into());
    sim.files.insert(sim.places.llama_source().join("CMakeLists.txt"));
    assert_eq!(sim.set_up().await.unwrap(), 0);
    assert!(!sim.ran.iter().any(|line| line.starts_with("git clone")) && sim.ran.iter().any(|line| line.starts_with("cmake --build")));

    // A source that is not the pinned release is not built.
    let mut sim = Sim::fresh().answer(&[true]);
    sim.have_capyctl("/usr/bin/capyctl", "0.3.2");
    sim.head = "0000000000000000000000000000000000000000".into();
    let stopped = sim.stopped().await;
    assert!(stopped.contains("is not llama.cpp v1.1.0") && stopped.contains("Delete that directory"), "{stopped}");
    assert!(!sim.ran.iter().any(|line| line.starts_with("cmake")));
}

#[tokio::test]
async fn a_service_that_never_answers_stops_after_a_bounded_wait_and_names_the_journal() {
    let mut sim = Sim::ready().answer(&[true]);
    sim.server = false;
    sim.never_answers = true;
    let stopped = sim.stopped().await;
    assert!(stopped.starts_with("CapyCTL's service was started, but its server did not answer within 60 seconds."), "{stopped}");
    assert!(stopped.contains("management_unavailable") && stopped.contains("journalctl --user -u capyctl-standalone -n 50"), "{stopped}");
    assert_eq!(sim.paused, SERVICE_WAIT);
    assert!(sim.used.is_empty());

    // One that takes a moment is waited for.
    let mut sim = Sim::ready().answer(&[true, false]);
    sim.server = false;
    sim.slow_by = 3;
    sim.stopped().await;
    assert!(sim.text().contains("started CapyCTL's service (capyctl-standalone), now and at every login"), "{}", sim.text());
    assert!(sim.paused > Duration::ZERO && sim.paused < SERVICE_WAIT);

    // systemd refusing is shown, and saying no starts nothing.
    let mut sim = Sim::ready().answer(&[true]).failing("enable");
    sim.server = false;
    let stopped = sim.stopped().await;
    assert!(stopped.contains("systemd did not start capyctl-standalone (exit code 1)") && stopped.contains("Failed to enable unit"), "{stopped}");
    let mut sim = Sim::ready().answer(&[false]);
    sim.server = false;
    let stopped = sim.stopped().await;
    assert!(stopped.contains("Start it with: systemctl --user enable --now capyctl-standalone"), "{stopped}");
    assert!(sim.changes().is_empty());
}

#[tokio::test]
async fn a_keystone_without_its_service_gets_the_unit_from_the_installer() {
    let mut sim = Sim::ready_keystone().answer(&[true, true, false]);
    sim.server = false;
    sim.units.clear();
    sim.active.clear();
    sim.stopped().await;
    assert_eq!(sim.asked[0], ("Download and run Keystone's installer to add the service?".to_string(), false));
    assert!(sim.changes()[1].ends_with("keystone-install.sh --systemd standalone"), "{:?}", sim.changes());
    assert_eq!(sim.changes()[2], "systemctl --user enable --now keystone-standalone");

    // The installer now brings Keystone, which is not CapyCTL's service: a CapyCTL without
    // its unit is told how to go on, and nothing is installed beside it.
    let mut sim = Sim::ready().answer(&[true, true, true]);
    sim.server = false;
    sim.units.clear();
    sim.active.clear();
    let stopped = sim.stopped().await;
    assert!(stopped.contains("CapyCTL is now called Keystone") && stopped.contains("capyctl start standalone"), "{stopped}");
    assert!(sim.asked.is_empty() && sim.changes().is_empty(), "{:?}", sim.changes());

    // Without systemd there is no service to set up: the command to run by hand is given.
    let mut sim = Sim::ready();
    sim.server = false;
    sim.path.remove("systemctl");
    let stopped = sim.stopped().await;
    assert!(stopped.contains("systemctl was not found") && stopped.contains("capyctl start standalone"), "{stopped}");
}

#[tokio::test]
async fn keystone_is_used_when_both_are_there_and_capyctls_running_service_is_stopped_only_with_a_yes() {
    // CapyCTL as an earlier setup left it, and Keystone installed beside it since.
    let mut sim = Sim::ready().answer(&[true, true, true, true]);
    sim.have_keystone("0.5.0");
    sim.units.insert("keystone-standalone".into());
    sim.write_config("");
    sim.server = false;
    // Keystone starts without CapyCTL's state, its engines included.
    sim.engines.clear();
    sim.path.insert("llama-server".into(), "/opt/llama/bin/llama-server".into());
    sim.files.insert("/opt/llama/bin/llama-server".into());
    sim.rows = vec![recipe(true)];
    assert_eq!(sim.set_up().await.unwrap(), 0);
    let text = sim.text();
    assert!(text.contains("CapyCTL's service (capyctl-standalone) is running, and Keystone cannot start beside it"), "{text}");
    assert_eq!(
        sim.changes(),
        [
            "keystone engine add /opt/llama/bin/llama-server --name llamacpp",
            "systemctl --user disable --now capyctl-standalone",
            "systemctl --user enable --now keystone-standalone",
            "systemctl --user restart omakai.service",
        ]
    );
    assert_eq!(sim.config().capyctl.api_key_file, Some(sim.places.credentials(Program::Keystone)));

    // Saying no leaves CapyCTL running and starts nothing.
    let mut sim = Sim::ready().answer(&[true, false]);
    sim.have_keystone("0.5.0");
    sim.units.insert("keystone-standalone".into());
    sim.server = false;
    sim.engines.clear();
    sim.path.insert("llama-server".into(), "/opt/llama/bin/llama-server".into());
    sim.files.insert("/opt/llama/bin/llama-server".into());
    let stopped = sim.stopped().await;
    assert!(stopped.contains("Stop it with: systemctl --user disable --now capyctl-standalone"), "{stopped}");
    assert!(sim.active.contains("capyctl-standalone") && !sim.changes().iter().any(|line| line.starts_with("systemctl")), "{:?}", sim.changes());
    assert_eq!(sim.asked[1], ("Stop CapyCTL's service and keep it from starting at login (systemctl --user disable --now capyctl-standalone)?".to_string(), true));
}

#[tokio::test]
async fn a_key_or_binary_of_the_other_program_in_the_settings_is_named_and_left() {
    // The settings name CapyCTL's key, and the program found is Keystone.
    let mut sim = Sim::ready_keystone();
    let capy_key = sim.places.credentials(Program::Capyctl);
    sim.write_config(&format!("[capyctl]\napi_key_file = {}\n", toml::Value::String(capy_key.display().to_string())));
    let before = std::fs::read_to_string(&sim.places.config_file).unwrap();
    let stopped = sim.stopped().await;
    assert!(stopped.contains("names CapyCTL's API key (~/.local/state/capyctl/identity/credentials)") && stopped.contains("to ~/.local/state/keystone/identity/credentials"), "{stopped}");
    assert_eq!(std::fs::read_to_string(&sim.places.config_file).unwrap(), before);

    let check = Options { yes: false, check: true };
    run_in(&mut sim, &check, true).await.unwrap();
    assert!(sim.said.iter().any(|line| line.starts_with("--  settings  config.toml names CapyCTL's API key")), "{:?}", sim.said);

    // A binary path that is gone, while Keystone is where its installer put it.
    let mut sim = Sim::ready_keystone();
    let key = sim.places.credentials(Program::Keystone);
    sim.write_config(&format!("[capyctl]\nbinary = \"/opt/old/capyctl\"\napi_key_file = {}\n", toml::Value::String(key.display().to_string())));
    let stopped = sim.stopped().await;
    assert!(stopped.contains("sets `binary` under `[capyctl]` to /opt/old/capyctl") && stopped.contains("~/.local/bin/keystone"), "{stopped}");

    // Tilde paths matching the found Keystone are accepted, and a tilde path pointing to
    // the other program is caught; when both binary and api_key_file are stale, both are reported.
    let mut sim = Sim::ready_keystone();
    sim.write_config("[capyctl]\nbinary = \"~/.local/bin/keystone\"\napi_key_file = \"~/.local/state/keystone/identity/credentials\"\n");
    run_in(&mut sim, &check, true).await.unwrap();
    assert!(sim.said.iter().any(|line| line == "ok  settings  config.toml has what the daemon needs to reach Keystone"), "{:?}", sim.said);

    let mut sim = Sim::ready_keystone();
    sim.write_config("[capyctl]\nbinary = \"~/old/capyctl\"\napi_key_file = \"~/.local/state/capyctl/identity/credentials\"\n");
    let stopped = sim.stopped().await;
    assert!(stopped.contains("sets `binary` under `[capyctl]` to ~/old/capyctl"), "{stopped}");
    assert!(stopped.contains("names CapyCTL's API key (~/.local/state/capyctl/identity/credentials)"), "{stopped}");
}

#[tokio::test]
async fn a_capyctl_server_run_some_other_way_is_left_alone() {
    let mut sim = Sim::ready();
    sim.units.clear();
    sim.active.clear();
    sim.path.remove("systemctl");
    sim.rows = vec![recipe(true)];
    assert_eq!(sim.set_up().await.unwrap(), 0);
    assert!(sim.changes().is_empty(), "{:?}", sim.changes());
}

#[tokio::test]
async fn without_the_daemon_everything_but_the_model_is_done() {
    let mut sim = Sim::fresh().answer(&[true, true, true]);
    sim.daemon = Daemon::Down;
    let stopped = sim.stopped().await;
    assert!(stopped.starts_with("The Omakai daemon is not running") && stopped.contains("Start it with: omakai daemon start."), "{stopped}");
    assert!(sim.server && sim.engines == [ENGINE] && sim.used.is_empty());
    assert!(sim.text().contains("Done now: installed Keystone 0.5.0"), "{}", sim.text());
    assert_eq!(sim.changes().last().copied(), Some("systemctl --user enable --now keystone-standalone"));
}

#[tokio::test]
async fn the_daemon_is_restarted_for_new_settings_only_with_a_yes_and_waited_for() {
    let mut sim = Sim::ready().answer(&[false]);
    sim.write_config("");
    let stopped = sim.stopped().await;
    assert!(stopped.contains("still runs with the old settings") && stopped.contains("omakai daemon restart"), "{stopped}");
    assert!(sim.changes().is_empty() && sim.config().capyctl.api_key_file.is_some());

    let mut sim = Sim::ready().answer(&[true]);
    sim.write_config("");
    sim.daemon_after_restart = Some(Daemon::Down);
    let stopped = sim.stopped().await;
    assert!(stopped.contains("was restarted but does not answer") && stopped.contains("journalctl --user -u omakai.service"), "{stopped}");
    assert_eq!(sim.paused, DAEMON_WAIT);
}

#[tokio::test]
async fn the_download_needs_the_hugging_face_command_and_a_failure_is_passed_on() {
    let mut sim = Sim::ready().answer(&[true]);
    sim.path.remove("hf");
    let stopped = sim.stopped().await;
    assert!(stopped.contains("Hugging Face command") && stopped.contains("sudo pacman -S uv"), "{stopped}");
    assert!(sim.asked.is_empty() && sim.used.is_empty());

    // `uvx` runs it as well.
    let mut sim = Sim::ready().answer(&[true]);
    sim.path.remove("hf");
    sim.path.insert("uvx".into(), "/usr/bin/uvx".into());
    assert_eq!(sim.set_up().await.unwrap(), 0);

    let mut sim = Sim::ready().answer(&[true]).failing("use");
    let stopped = sim.stopped().await;
    assert!(stopped.starts_with("Downloading the model for qwen-8gib failed.") && stopped.contains("goes on where it stopped"), "{stopped}");
}

#[tokio::test]
async fn yes_answers_every_question_without_asking() {
    let mut sim = Sim::fresh();
    assert_eq!(run_in(&mut sim, &Options { yes: true, check: false }, false).await.unwrap(), 0);
    assert!(sim.asked.is_empty());
    assert_eq!(sim.said.iter().filter(|line| line.ends_with("yes (--yes)")).count(), 5);
    assert_eq!(sim.used, ["capyctl:qwen-8gib"]);
}

#[tokio::test]
async fn without_a_terminal_nothing_is_asked_or_changed() {
    let mut sim = Sim::fresh();
    assert_eq!(run_in(&mut sim, &Options { yes: false, check: false }, false).await.unwrap(), 1);
    assert!(sim.asked.is_empty() && sim.changes().is_empty() && sim.used.is_empty());
    assert!(sim.said[0].contains("no terminal") && sim.said[0].contains("omakai model setup --yes"), "{}", sim.said[0]);
    assert!(sim.said[1].starts_with("ok  hardware"), "{}", sim.said[1]);
}

#[tokio::test]
async fn check_lists_each_step_with_what_fixes_it_and_changes_nothing() {
    let check = Options { yes: false, check: true };

    let mut sim = Sim::fresh();
    assert_eq!(run_in(&mut sim, &check, true).await.unwrap(), 1);
    assert_eq!(
        sim.said,
        [
            "ok  hardware  NVIDIA GPU with 8192 MiB, 32000 MiB of RAM; qwen-8gib fits",
            "--  keystone  not installed (Keystone, formerly CapyCTL). Install it with: omakai model setup",
            "--  engine    not looked at: Keystone comes first",
            "--  service   not looked at: Keystone comes first",
            "--  model     none running. Set one up with: omakai model setup",
            "",
            "Set up what is missing with: omakai model setup",
        ]
    );
    assert!(sim.ran.is_empty() && sim.asked.is_empty());

    // CapyCTL there, nothing else: each row names its own command.
    let mut sim = Sim::fresh();
    sim.have_capyctl("/usr/bin/capyctl", "0.3.2");
    sim.units.insert("capyctl-standalone".into());
    sim.files.insert(sim.places.credentials(Program::Capyctl));
    sim.daemon = Daemon::Down;
    assert_eq!(run_in(&mut sim, &check, true).await.unwrap(), 1);
    assert_eq!(
        sim.said[1..6],
        [
            "ok  capyctl   0.3.2 at /usr/bin/capyctl",
            "--  engine    no engine named llamacpp. Register a llama-server with: capyctl engine add <path to llama-server> --name llamacpp. Or have one built with: omakai model setup",
            "--  service   CapyCTL's server does not answer. Set it up with: omakai model setup",
            "--  settings  config.toml lacks `api_key_file` under `[capyctl]`. Write it with: omakai model setup",
            "--  model     unknown: the Omakai daemon is not running. Start it with: omakai daemon start",
        ]
    );
    assert!(sim.changes().is_empty() && !sim.places.config_file.exists());

    // With the engine, the service is one command away.
    sim.engines.push(ENGINE.into());
    sim.said.clear();
    run_in(&mut sim, &check, true).await.unwrap();
    assert_eq!(sim.said[3], "--  service   CapyCTL's server does not answer. Start it with: systemctl --user enable --now capyctl-standalone");

    // All there but the model: the one command left is the download.
    let mut sim = Sim::ready();
    assert_eq!(run_in(&mut sim, &check, true).await.unwrap(), 1);
    assert_eq!(sim.said[2..6], ["ok  engine    llamacpp is registered with CapyCTL", "ok  service   CapyCTL's server answers", "ok  settings  config.toml has what the daemon needs to reach CapyCTL", "--  model     none running. Download and start the recommended one with: omakai model use qwen-8gib"]);

    sim.daemon = Daemon::Up { model: Some(RUNNING.into()) };
    sim.said.clear();
    assert_eq!(run_in(&mut sim, &check, true).await.unwrap(), 0);
    assert_eq!(sim.said[5..], ["ok  model     qwen-8gib (32k context, local)", "", "Nothing is missing."]);
    assert!(sim.changes().is_empty());

    // A model from any source is a model: a laptop on an endpoint has nothing to set up.
    let mut sim = Sim::fresh();
    sim.machine.gpu_mib = None;
    sim.daemon = Daemon::Up { model: Some("desk (128k context, remote)".into()) };
    assert_eq!(run_in(&mut sim, &check, true).await.unwrap(), 0);
    assert!(sim.said[0].starts_with("--  hardware  no NVIDIA GPU was found") && sim.said[0].contains("omakai model endpoint add"), "{}", sim.said[0]);
    assert!(sim.text().ends_with("A model is running, so nothing has to be set up. The rows marked -- matter only for a local model through Keystone."));

    // Without one, a machine nothing fits is not told to run a setup that would stop at once.
    sim.daemon = Daemon::Up { model: None };
    sim.said.clear();
    assert_eq!(run_in(&mut sim, &check, true).await.unwrap(), 1);
    assert!(sim.text().ends_with("No local model fits this machine. Use one of the sources named above, then pick it with: omakai model"), "{}", sim.text());
}

#[test]
fn versions_are_read_from_what_capyctl_prints() {
    assert_eq!(parse_version("capyctl 0.3.2\n"), Some([0, 3, 2]));
    assert_eq!(parse_version("capyctl v0.2.3"), Some([0, 2, 3]));
    assert_eq!(parse_version("capyctl 1.0.0-rc1 (abc)"), Some([1, 0, 0]));
    assert_eq!(parse_version("capyctl\nusage: capyctl"), None);
    // Keystone prints its own name; every Keystone is new enough.
    assert_eq!(parse_version("keystone 0.5.0\n"), Some([0, 5, 0]));
    assert!(parse_version("keystone 0.5.0").is_some_and(|version| version >= MIN_CAPYCTL));
    // Compared as numbers, not as text: 0.10 is newer than 0.2.
    for (said, enough) in [("capyctl 0.2.3", true), ("capyctl 0.10.0", true), ("capyctl 1.0.0", true), ("capyctl 0.2.2", false), ("capyctl 0.1.12", false)] {
        assert_eq!(parse_version(said).is_some_and(|version| version >= MIN_CAPYCTL), enough, "{said}");
    }
}

#[test]
fn an_engine_is_found_by_its_profile_name_in_any_listing() {
    for listing in [
        r#"[{"name":"llamacpp","engine":"llamacpp"}]"#,
        r#"{"engines":[{"profile":"llamacpp","version":"1.1.0"}]}"#,
        // As CapyCTL 0.2.3 really answers `engine list --json` and `list engines --json`.
        r#"{"api_version":"1","engines":[{"custom":true,"deployments":["qwen"],"engine":"llamacpp","executable":"/opt/llama/bin/llama-server","host":"box"}]}"#,
        r#"{"hosts":[{"name":"box","engines":{"llamacpp":{"version":"1.1.0"}}}]}"#,
        "PROFILE    ENGINE     VERSION\nllamacpp   llamacpp   1.1.0+17152752\n",
    ] {
        assert!(lists_engine(listing, "llamacpp"), "{listing}");
    }
    for listing in [
        "[]",
        r#"[{"name":"vllm","engine":"vllm"}]"#,
        // A profile of another name that runs llama.cpp is not the one the recipes ask for.
        r#"[{"name":"llamacpp-nightly","engine":"llamacpp"}]"#,
        "PROFILE   ENGINE   VERSION\nvllm      vllm     0.31.0\n",
        "",
    ] {
        assert!(!lists_engine(listing, "llamacpp"), "{listing}");
    }
}

#[test]
fn settings_are_added_to_the_file_and_what_the_user_wrote_stays() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("omakai/config.toml");
    let key = ("api_key_file", "/k/credentials".to_string());
    let binary = ("binary", "/b/capyctl".to_string());
    let read = |path: &Path| std::fs::read_to_string(path).unwrap();
    let capyctl = |path: &Path| Config::load_from(path).unwrap().capyctl;

    // No file yet: it is created with the table.
    assert_eq!(write_capyctl(&path, &[binary.clone(), key.clone()]).unwrap(), Wrote::Keys(vec!["binary", "api_key_file"]));
    assert_eq!(read(&path), "# Keystone (formerly CapyCTL), as `omakai model setup` found it.\n[capyctl]\nbinary = \"/b/capyctl\"\napi_key_file = \"/k/credentials\"\n");
    // Again: nothing is added twice.
    assert_eq!(write_capyctl(&path, &[binary.clone(), key.clone()]).unwrap(), Wrote::Nothing);
    assert_eq!(read(&path).matches("[capyctl]").count(), 1);

    // Other settings stay, with or without a final newline.
    for before in ["[agent]\nmax_steps = 9", "[agent]\nmax_steps = 9\n", "[agent]\nmax_steps = 9\n\n"] {
        std::fs::write(&path, before).unwrap();
        assert_eq!(write_capyctl(&path, std::slice::from_ref(&key)).unwrap(), Wrote::Keys(vec!["api_key_file"]));
        assert_eq!(read(&path), "[agent]\nmax_steps = 9\n\n# Keystone (formerly CapyCTL), as `omakai model setup` found it.\n[capyctl]\napi_key_file = \"/k/credentials\"\n");
    }

    // A table the user wrote gets the missing line under its heading; every other byte stays.
    let before = "# mine\n[capyctl] # the model server\n  start_timeout_secs = 600   # slow disk\n\n[agent]\nmax_steps = 9\n";
    std::fs::write(&path, before).unwrap();
    assert_eq!(write_capyctl(&path, std::slice::from_ref(&key)).unwrap(), Wrote::Keys(vec!["api_key_file"]));
    assert_eq!(read(&path), before.replace("server\n", "server\napi_key_file = \"/k/credentials\"\n"));
    assert_eq!((capyctl(&path).start_timeout_secs, capyctl(&path).api_key_file), (600, Some("/k/credentials".into())));

    // A value the user set is theirs, whatever it says: only what is missing is added.
    let before = "[capyctl]\nbinary = \"/opt/capyctl\"\napi_key_file = \"/mine\"\n";
    std::fs::write(&path, before).unwrap();
    assert_eq!(write_capyctl(&path, &[binary.clone(), key.clone()]).unwrap(), Wrote::Nothing);
    assert_eq!(read(&path), before);
    std::fs::write(&path, "[capyctl]\nbinary = \"/opt/capyctl\"").unwrap();
    assert_eq!(write_capyctl(&path, &[binary.clone(), key.clone()]).unwrap(), Wrote::Keys(vec!["api_key_file"]));
    assert_eq!(read(&path), "[capyctl]\napi_key_file = \"/k/credentials\"\nbinary = \"/opt/capyctl\"");

    // A `[capyctl]` inside a string is not the table, and Windows line endings are kept.
    let before = "[model]\ndefault_recipe = \"\"\"\n[capyctl]\n\"\"\"\n\n[capyctl]\r\nstop_timeout_secs = 30\r\n";
    std::fs::write(&path, before).unwrap();
    assert_eq!(write_capyctl(&path, std::slice::from_ref(&key)).unwrap(), Wrote::Keys(vec!["api_key_file"]));
    assert_eq!(read(&path), "[model]\ndefault_recipe = \"\"\"\n[capyctl]\n\"\"\"\n\n[capyctl]\r\napi_key_file = \"/k/credentials\"\r\nstop_timeout_secs = 30\r\n");

    // A path with a quote or a backslash in it is still one TOML string.
    std::fs::write(&path, "").unwrap();
    let odd = ("api_key_file", "/k/it's \"here\"\\x".to_string());
    assert_eq!(write_capyctl(&path, std::slice::from_ref(&odd)).unwrap(), Wrote::Keys(vec!["api_key_file"]));
    assert_eq!(capyctl(&path).api_key_file, Some(PathBuf::from("/k/it's \"here\"\\x")));

    // Written some other way: nothing is changed.
    for theirs in ["capyctl = { binary = \"/opt/capyctl\" }\n", "capyctl.binary = \"/opt/capyctl\"\n", "capyctl = 3\n"] {
        std::fs::write(&path, theirs).unwrap();
        assert_eq!(write_capyctl(&path, std::slice::from_ref(&key)).unwrap(), Wrote::ByHand, "{theirs}");
        assert_eq!(read(&path), theirs);
    }

    // A file that does not parse is an error, and is not touched.
    std::fs::write(&path, "[capyctl\n").unwrap();
    assert!(write_capyctl(&path, std::slice::from_ref(&key)).unwrap_err().to_string().contains("invalid config"));
    assert_eq!(read(&path), "[capyctl\n");
}

#[tokio::test]
async fn settings_written_another_way_are_left_and_the_lines_to_add_are_given() {
    let mut sim = Sim::ready();
    sim.write_config("capyctl.start_timeout_secs = 600\n");
    let stopped = sim.stopped().await;
    assert!(stopped.contains("in a way Omakai does not edit") && stopped.contains("api_key_file = \"") && stopped.contains("omakai daemon restart"), "{stopped}");
    assert_eq!(std::fs::read_to_string(&sim.places.config_file).unwrap(), "capyctl.start_timeout_secs = 600\n");
}

#[test]
fn paths_are_shown_the_way_the_user_writes_them() {
    let places = Places { home: "/h".into(), data: "/h/.local/share/omakai".into(), config_file: "/h/.config/omakai/config.toml".into(), scratch: "/h/run".into() };
    assert_eq!(places.show(&places.llama_server()), "~/.local/share/omakai/llama.cpp/v1.1.0/build/bin/llama-server");
    assert_eq!(places.show(Path::new("/usr/bin/capyctl")), "/usr/bin/capyctl");
}
