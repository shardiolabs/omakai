//! Keeps the local model loaded only while it is useful.
//!
//! In `smart` mode the model is put to sleep (stopped, its memory freed) when nobody has
//! used it for a while, sooner on battery, when the screen is locked, or when another
//! program starts using the GPU. It is loaded again as soon as a client says a question is
//! coming (the popup opened), so it is usually ready before the question is typed; a
//! question that arrives first waits for it. In `always_on` mode it is never put to sleep.
//! A model the user stopped stays stopped until they ask something or choose one.

use crate::Hub;
use anyhow::Result;
use omakai_core::config::ModelConfig;
use omakai_core::{ModelManager, SwitchProgress};
use omakai_proto::KeepMode;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// How often the keeper looks at the machine.
const TICK: Duration = Duration::from_secs(5);
/// GPU memory a program must hold to count as wanting the GPU.
const GPU_WANTED_MIB: u64 = 512;
/// A model used this recently is never put to sleep, whatever else is true.
const GRACE_GPU: Duration = Duration::from_secs(20);
const GRACE_LOCKED: Duration = Duration::from_secs(30);

/// What the machine looks like right now.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Signals {
    pub on_battery: bool,
    pub locked: bool,
    /// A program that was not on the GPU when the model was loaded is on it now.
    pub gpu_contended: bool,
}

/// Why the model should be put to sleep now, if it should.
pub fn decide(mode: KeepMode, idle: Duration, busy: bool, signals: &Signals, config: &ModelConfig) -> Option<&'static str> {
    if mode == KeepMode::AlwaysOn || busy {
        return None;
    }
    if config.yield_gpu && signals.gpu_contended && idle >= GRACE_GPU {
        return Some("another program is using the GPU");
    }
    if config.sleep_when_locked && signals.locked && idle >= GRACE_LOCKED {
        return Some("the screen is locked");
    }
    let limit = if signals.on_battery { config.sleep_after_secs_on_battery } else { config.sleep_after_secs };
    (limit > 0 && idle >= Duration::from_secs(limit)).then_some(if signals.on_battery { "idle on battery" } else { "idle" })
}

struct Inner {
    mode: KeepMode,
    /// The model the keeper put to sleep (or has not loaded yet), loaded again on demand.
    asleep: Option<String>,
    /// Whether a model load is currently in progress.
    loading: bool,
    last_use: Instant,
    /// Programs on the GPU when the model was loaded, the model's own server among them.
    gpu_baseline: Option<HashSet<u32>>,
    /// Whether the named recipe holds local memory (an endpoint does not).
    holds_memory: Option<(String, bool)>,
}

pub struct Keeper {
    models: Arc<dyn ModelManager>,
    hub: Arc<Hub>,
    config: ModelConfig,
    /// What to load when nothing is recorded as asleep and a question arrives.
    preferred: Box<dyn Fn() -> Option<String> + Send + Sync>,
    mode_file: PathBuf,
    inner: Mutex<Inner>,
    /// One load at a time; whoever needs the model waits for the load in progress.
    waking: tokio::sync::Mutex<()>,
}

impl Keeper {
    pub fn new(
        models: Arc<dyn ModelManager>,
        hub: Arc<Hub>,
        config: ModelConfig,
        preferred: Box<dyn Fn() -> Option<String> + Send + Sync>,
        mode_file: PathBuf,
    ) -> Arc<Self> {
        let chosen = std::fs::read_to_string(&mode_file).ok().and_then(|text| parse_mode(text.trim()));
        let mode = chosen.or_else(|| parse_mode(&config.keep)).unwrap_or_else(|| {
            tracing::warn!("model.keep = {:?} is neither `smart` nor `always_on`; using smart", config.keep);
            KeepMode::Smart
        });
        let keeper = Arc::new(Self {
            models,
            hub,
            config,
            preferred,
            mode_file,
            inner: Mutex::new(Inner {
                mode,
                asleep: None,
                loading: false,
                last_use: Instant::now(),
                gpu_baseline: None,
                holds_memory: None,
            }),
            waking: tokio::sync::Mutex::new(()),
        });
        keeper.publish();
        keeper
    }

    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn publish(&self) {
        let (mode, asleep, loading) = {
            let inner = self.inner();
            (inner.mode, inner.asleep.clone(), inner.loading)
        };
        self.hub.set_keep(mode, asleep, loading);
    }

    fn set_loading(&self, loading: bool) {
        self.inner().loading = loading;
        self.publish();
    }

    pub fn mode(&self) -> KeepMode {
        self.inner().mode
    }

    /// The model was used, or is about to be.
    pub fn touch(&self) {
        self.inner().last_use = Instant::now();
    }

    /// The user chose and started a model themselves.
    pub async fn started(&self) {
        // Update state *before* awaiting `gpu_programs()` so the sleep loop cannot put a
        // freshly loaded model back to sleep during baseline collection.
        {
            let mut inner = self.inner();
            inner.asleep = None;
            inner.loading = false;
            inner.last_use = Instant::now();
            inner.holds_memory = None;
        }
        self.publish();
        let baseline = gpu_programs().await;
        self.inner().gpu_baseline = baseline;
    }

    /// Switch to `name` serialized against sleep/wake, reporting `loading` state.
    /// `download_ok` is the download command the person agreed to, if they were asked.
    pub async fn use_recipe(
        &self,
        name: &str,
        download_ok: Option<&str>,
        progress: mpsc::Sender<SwitchProgress>,
    ) -> Result<omakai_proto::ActiveModel> {
        self.touch();
        let _one_at_a_time = self.waking.lock().await;
        self.touch();
        self.set_loading(true);
        let outcome = self.models.use_recipe_allowing(name, download_ok, progress).await;
        match &outcome {
            Ok(_) => self.started().await,
            Err(_) => self.set_loading(false),
        }
        outcome
    }

    /// Stop the running model serialized against sleep/wake so the user's explicit stop
    /// cannot be raced into `asleep` by `Keeper::run`.
    pub async fn stop(&self) -> Result<()> {
        self.touch();
        let _one_at_a_time = self.waking.lock().await;
        self.models.stop().await?;
        self.stopped();
        Ok(())
    }

    /// The user stopped the model themselves: it is not loaded again on a mere hint.
    pub fn stopped(&self) {
        {
            let mut inner = self.inner();
            inner.asleep = None;
            inner.loading = false;
            inner.holds_memory = None;
            inner.last_use = Instant::now();
        }
        self.publish();
    }

    /// Nothing is running at start: remember what to load when it is first needed.
    pub fn sleep_until_needed(&self, recipe: String) {
        self.inner().asleep = Some(recipe);
        self.publish();
    }

    pub async fn set_mode(self: &Arc<Self>, mode: KeepMode) -> Result<()> {
        if let Some(dir) = self.mode_file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&self.mode_file, format!("{}\n", mode_name(mode)))?;
        self.inner().mode = mode;
        self.touch();
        self.publish();
        if mode == KeepMode::AlwaysOn {
            let keeper = self.clone();
            tokio::spawn(async move {
                if let Err(e) = keeper.ensure_awake(false, None).await {
                    tracing::warn!("could not load the model for always-on: {e:#}");
                }
            });
        }
        Ok(())
    }

    /// Make sure a model is running. `question`: someone is waiting for an answer, so a
    /// model the user stopped is loaded too and a busy GPU does not hold it back; without
    /// it this is a hint and only a sleeping model is loaded. `Ok(false)`: nothing to load.
    pub async fn ensure_awake(&self, question: bool, progress: Option<mpsc::Sender<SwitchProgress>>) -> Result<bool> {
        self.touch();
        // Behind a sleep that is in progress: the model it is unloading must not be used.
        let _one_at_a_time = self.waking.lock().await;
        self.touch();
        if self.models.client().await.is_ok() {
            return Ok(true);
        }
        let asleep = self.inner().asleep.clone();
        let Some(recipe) = asleep.or_else(|| if question { (self.preferred)() } else { None }) else { return Ok(false) };
        if !question && self.config.yield_gpu && self.gpu_contended().await {
            return Ok(false);
        }
        let progress = progress.unwrap_or_else(|| {
            let (tx, mut rx) = mpsc::channel(16);
            tokio::spawn(async move { while rx.recv().await.is_some() {} });
            tx
        });
        tracing::info!(%recipe, "loading the model: it is needed");
        self.set_loading(true);
        let started = Instant::now();
        let outcome = self.models.use_recipe(&recipe, progress).await;
        match &outcome {
            Ok(_) => {
                tracing::info!(%recipe, ms = started.elapsed().as_millis() as u64, "model loaded");
                self.hub.set_model_problem(None);
                self.started().await;
            }
            Err(e) => {
                self.set_loading(false);
                // The status says this from now on, instead of "asleep, loads when you ask".
                self.hub.set_model_problem(Some(format!("{recipe} could not be loaded: {e:#}")));
            }
        }
        outcome.map(|_| true)
    }

    async fn gpu_contended(&self) -> bool {
        let Some(baseline) = self.inner().gpu_baseline.clone() else { return false };
        // Only a program that takes real GPU memory counts: on a machine whose screen runs
        // on this GPU every new window is a GPU program, and those must not unload the model.
        gpu_usage().await.is_some_and(|now| now.iter().any(|(pid, mib)| !baseline.contains(pid) && *mib >= GPU_WANTED_MIB))
    }

    /// Run until `shutdown` is cancelled: put the model to sleep when [`decide`] says so.
    pub async fn run(self: Arc<Self>, shutdown: omakai_core::CancellationToken) {
        loop {
            tokio::select! {
                _ = tokio::time::sleep(TICK) => {}
                _ = shutdown.cancelled() => break,
            }
            if self.mode() == KeepMode::AlwaysOn {
                continue;
            }
            let Some(active) = self.models.active().await else { continue };
            let busy = self.hub.busy();
            if busy {
                self.touch();
                continue;
            }
            let idle = self.inner().last_use.elapsed();
            if idle < GRACE_GPU {
                continue;
            }
            let known = self.inner().holds_memory.as_ref().and_then(|(r, h)| (r == &active.recipe).then_some(*h));
            let holds = match known {
                Some(holds) => holds,
                None => {
                    // An endpoint runs somewhere else: there is nothing here to free.
                    // Only cache when `models.list()` succeeded so transient errors do not
                    // permanently disable sleeping.
                    let Ok(all) = self.models.list().await else { continue };
                    let holds = all
                        .iter()
                        .any(|r| r.name == active.recipe && matches!(r.provider.as_str(), "capyctl" | "omarchy"));
                    self.inner().holds_memory = Some((active.recipe.clone(), holds));
                    holds
                }
            };
            if !holds {
                continue;
            }
            let battery = tokio::task::spawn_blocking(on_battery).await.unwrap_or(false);
            let signals = Signals { on_battery: battery, locked: locked().await, gpu_contended: self.gpu_contended().await };
            let Some(why) = decide(self.mode(), idle, busy, &signals, &self.config) else { continue };
            let _one_at_a_time = self.waking.lock().await;
            if shutdown.is_cancelled()
                || self.mode() == KeepMode::AlwaysOn
                || self.hub.busy()
                || self.inner().last_use.elapsed() < GRACE_GPU
            {
                continue; // someone came back or switched mode while we looked
            }
            // Confirm the same model is still running (an explicit `ModelStop` or `ModelUse`
            // may have run before we acquired `waking`).
            let still_same = self.models.active().await.is_some_and(|now| now.recipe == active.recipe);
            if !still_same {
                continue;
            }
            tracing::info!(recipe = %active.recipe, why, idle_secs = idle.as_secs(), "putting the model to sleep");
            match self.models.stop().await {
                Ok(()) => {
                    self.inner().asleep = Some(active.recipe.clone());
                    self.publish();
                }
                Err(e) => tracing::warn!("could not put the model to sleep: {e:#}"),
            }
        }
    }
}

pub fn parse_mode(text: &str) -> Option<KeepMode> {
    match text {
        "smart" => Some(KeepMode::Smart),
        "always_on" | "always-on" | "always" => Some(KeepMode::AlwaysOn),
        _ => None,
    }
}

pub fn mode_name(mode: KeepMode) -> &'static str {
    match mode {
        KeepMode::Smart => "smart",
        KeepMode::AlwaysOn => "always_on",
    }
}

/// True when the machine has mains power supplies and none of them is plugged in.
fn on_battery() -> bool {
    let Ok(entries) = std::fs::read_dir("/sys/class/power_supply") else { return false };
    let mains: Vec<bool> = entries
        .flatten()
        .filter(|e| std::fs::read_to_string(e.path().join("type")).is_ok_and(|t| t.trim() == "Mains"))
        .map(|e| std::fs::read_to_string(e.path().join("online")).is_ok_and(|o| o.trim() == "1"))
        .collect();
    !mains.is_empty() && !mains.iter().any(|online| *online)
}

async fn output(program: &str, args: &[&str]) -> Option<String> {
    let run = tokio::process::Command::new(program).args(args).stdin(std::process::Stdio::null()).kill_on_drop(true).output();
    let out = tokio::time::timeout(Duration::from_secs(5), run).await.ok()?.ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

async fn locked() -> bool {
    output("pgrep", &["-x", "hyprlock"]).await.is_some()
}

/// The programs on the NVIDIA GPU, compute and graphics. `None` without an NVIDIA GPU.
async fn gpu_programs() -> Option<HashSet<u32>> {
    gpu_usage().await.map(|all| all.into_iter().map(|(pid, _)| pid).collect())
}

/// Each program on the NVIDIA GPU with the memory it holds, in MiB.
async fn gpu_usage() -> Option<Vec<(u32, u64)>> {
    output("nvidia-smi", &["pmon", "-c", "1", "-s", "m"]).await.map(|text| parse_pmon(&text))
}

/// `nvidia-smi pmon -s m` prints `# gpu pid type fb ...` headers, then one line per
/// program (`0 1234 C 7822 ...`, memory in MiB), or `0 - - - ...` when there is none.
pub fn parse_pmon(text: &str) -> Vec<(u32, u64)> {
    text.lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .filter_map(|l| {
            let mut cells = l.split_whitespace().skip(1);
            let pid = cells.next()?.parse().ok()?;
            let memory = cells.nth(1).and_then(|fb| fb.parse().ok()).unwrap_or(0);
            Some((pid, memory))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> ModelConfig {
        ModelConfig { sleep_after_secs: 900, sleep_after_secs_on_battery: 180, ..ModelConfig::default() }
    }
    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn always_on_and_busy_never_sleep() {
        let all = Signals { on_battery: true, locked: true, gpu_contended: true };
        assert_eq!(decide(KeepMode::AlwaysOn, secs(99_999), false, &all, &config()), None);
        assert_eq!(decide(KeepMode::Smart, secs(99_999), true, &all, &config()), None);
    }

    #[test]
    fn idle_limit_depends_on_power() {
        let ac = Signals::default();
        let battery = Signals { on_battery: true, ..Signals::default() };
        assert_eq!(decide(KeepMode::Smart, secs(200), false, &ac, &config()), None);
        assert_eq!(decide(KeepMode::Smart, secs(200), false, &battery, &config()), Some("idle on battery"));
        assert_eq!(decide(KeepMode::Smart, secs(900), false, &ac, &config()), Some("idle"));
        let never = ModelConfig { sleep_after_secs: 0, ..config() };
        assert_eq!(decide(KeepMode::Smart, secs(99_999), false, &ac, &never), None);
    }

    #[test]
    fn lock_and_gpu_sleep_sooner_but_not_at_once() {
        let locked = Signals { locked: true, ..Signals::default() };
        let gpu = Signals { gpu_contended: true, ..Signals::default() };
        assert_eq!(decide(KeepMode::Smart, secs(10), false, &locked, &config()), None);
        assert_eq!(decide(KeepMode::Smart, secs(30), false, &locked, &config()), Some("the screen is locked"));
        assert_eq!(decide(KeepMode::Smart, secs(10), false, &gpu, &config()), None);
        assert_eq!(decide(KeepMode::Smart, secs(20), false, &gpu, &config()), Some("another program is using the GPU"));
        let off = ModelConfig { sleep_when_locked: false, yield_gpu: false, ..config() };
        assert_eq!(decide(KeepMode::Smart, secs(60), false, &Signals { locked: true, gpu_contended: true, on_battery: false }, &off), None);
    }

    #[test]
    fn pmon_lists_programs_with_their_memory() {
        let text = "# gpu         pid   type     fb   ccpm    command \n# Idx           #    C/G     MB     MB    name \n    0      40728     C   7822      0    llama-server   \n    0       2211     G    180      0    browser        \n    0       3000   C+G      -      0    odd            \n";
        assert_eq!(parse_pmon(text), vec![(40728, 7822), (2211, 180), (3000, 0)]);
        assert!(parse_pmon("# gpu pid type fb\n    0          -     -      -      -    -              \n").is_empty());
    }

    #[test]
    fn mode_names_round_trip() {
        for mode in [KeepMode::Smart, KeepMode::AlwaysOn] {
            assert_eq!(parse_mode(mode_name(mode)), Some(mode));
        }
        assert_eq!(parse_mode("always"), Some(KeepMode::AlwaysOn));
        assert_eq!(parse_mode("sometimes"), None);
    }
}
