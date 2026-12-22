//! Recipes: a Keystone `deployment.yaml` used as it is, optionally a `manifest.yaml`
//! (custom engine) and optionally `omakai.toml`, Omakai's own index file with what the
//! picker shows: hardware needed, context, measured speed, tool-call score, download.

use anyhow::{Context, Result, anyhow};
use omakai_proto::RecipeInfo;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The three directories Omakai owns. Tests pass temporary ones.
#[derive(Debug, Clone)]
pub struct Dirs {
    pub config: PathBuf,
    pub data: PathBuf,
    pub share: PathBuf,
    /// Copies that can be fetched again (a recipe repository being looked at).
    pub cache: PathBuf,
}

impl Dirs {
    /// The real directories (`OMAKAI_*` overrides included).
    pub fn from_env() -> Self {
        use omakai_proto::paths;
        Self { config: paths::config_dir(), data: paths::data_dir(), share: paths::system_share_dir(), cache: paths::cache_dir() }
    }
    pub fn user_recipes(&self) -> PathBuf {
        self.config.join("recipes")
    }
    pub fn community_recipes(&self) -> PathBuf {
        self.data.join("recipes")
    }
    pub fn model_toml(&self) -> PathBuf {
        self.config.join("model.toml")
    }
    /// Where recipe repositories are fetched to be looked at. Never searched for recipes.
    pub fn recipe_sources(&self) -> PathBuf {
        self.cache.join("recipe-sources")
    }
}

/// What this machine has. `None` means unknown, and unknown never rules a recipe out.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Hardware {
    /// Memory of the largest GPU.
    pub gpu_mib: Option<u32>,
    pub ram_mib: Option<u32>,
}

impl Hardware {
    pub async fn detect() -> Self {
        Self::detect_with("nvidia-smi", Path::new("/proc/meminfo")).await
    }

    pub async fn detect_with(nvidia_smi: &str, meminfo: &Path) -> Self {
        let gpu = tokio::process::Command::new(nvidia_smi)
            .args(["--query-gpu=memory.total", "--format=csv,noheader,nounits"])
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        let gpu_mib = match tokio::time::timeout(std::time::Duration::from_secs(10), gpu).await {
            Ok(Ok(out)) if out.status.success() => {
                String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.trim().parse::<u32>().ok()).max()
            }
            _ => None,
        };
        let ram_mib = std::fs::read_to_string(meminfo).ok().and_then(|text| {
            let line = text.lines().find(|l| l.starts_with("MemTotal:"))?;
            let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
            Some((kb / 1024) as u32)
        });
        Self { gpu_mib, ram_mib }
    }
}

/// `omakai.toml`. Every field is optional.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct Index {
    description: Option<String>,
    context_tokens: Option<u32>,
    tokens_per_second: Option<f32>,
    tool_call_score: Option<String>,
    gpu_mib: Option<u32>,
    ram_mib: Option<u32>,
    download_mib: Option<u32>,
    /// Listed and usable, but never the one Omakai suggests or starts by itself.
    optional: bool,
    download: Download,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct Download {
    command: Option<String>,
    check_path: Option<String>,
}

/// How the model files of a recipe get onto the machine, as far as the recipe says.
#[derive(Debug, Clone, PartialEq)]
pub enum Weights {
    /// `omakai.toml` gives a download command.
    Command,
    /// The deployment names a Hugging Face repository, which Keystone fetches itself
    /// the first time the deployment starts.
    Keystone,
    /// The deployment names a directory in Keystone's model store, and nothing Omakai
    /// reads says how the files get there.
    ByHand(String),
    /// The deployment names no model Omakai recognises.
    Unknown,
}

impl Weights {
    /// `command`, `keystone`, `by_hand` or `unknown`, for output a program reads.
    pub fn id(&self) -> &'static str {
        match self {
            Weights::Command => "command",
            Weights::Keystone => "keystone",
            Weights::ByHand(_) => "by_hand",
            Weights::Unknown => "unknown",
        }
    }

    /// What a person should know before using the recipe, or `None` when Omakai fetches
    /// the model itself.
    pub fn note(&self) -> Option<String> {
        match self {
            Weights::Command => None,
            Weights::Keystone => Some("Keystone downloads the model the first time it starts".into()),
            Weights::ByHand(model) => Some(format!("This recipe does not say how to fetch its model (`{model}` in Keystone's model store, ~/models); see its README or deployment.yaml")),
            Weights::Unknown => Some("This recipe does not say how to fetch its model; see its README or deployment.yaml".into()),
        }
    }
}

/// The largest recipe text file Omakai reads: a deployment, an index or a README.
pub const MAX_TEXT_BYTES: u64 = 256 * 1024;

#[derive(Debug, Clone)]
pub struct Recipe {
    /// The deployment name: also the recipe name and the `model` sent in chat requests.
    pub name: String,
    pub dir: PathBuf,
    /// `user`, `community` or `shipped`.
    pub source: String,
    pub deployment_file: PathBuf,
    /// `manifest.yaml`, when the recipe brings a custom engine.
    pub manifest: Option<PathBuf>,
    /// `engine:` in deployment.yaml.
    pub engine: Option<String>,
    pub description: String,
    pub context_tokens: Option<u32>,
    pub tokens_per_second: Option<f32>,
    pub tool_call_score: Option<String>,
    pub gpu_mib: Option<u32>,
    pub ram_mib: Option<u32>,
    pub download_mib: Option<u32>,
    /// `optional = true` in `omakai.toml`: the user can pick it, Omakai never does.
    pub optional: bool,
    /// Shell command that fetches the model, run in the recipe directory.
    pub download_command: Option<String>,
    /// Exists once the model is downloaded. `~` and paths relative to the recipe directory work.
    pub check_path: Option<PathBuf>,
    pub weights: Weights,
    /// `api:` in deployment.yaml, when it is not the chat API (`decisions`).
    pub api: Option<String>,
}

impl Recipe {
    /// Load the recipe in `dir`. The index file is optional, and a broken one is ignored
    /// with a warning: the recipe still works, the picker just shows less.
    pub fn load(dir: &Path, source: &str) -> Result<Self> {
        let deployment_file = dir.join("deployment.yaml");
        let text = std::fs::read_to_string(&deployment_file).with_context(|| format!("cannot read {}", deployment_file.display()))?;
        let yaml = yaml_scalars(&text);
        let name = yaml
            .get("name")
            .filter(|n| !n.is_empty())
            .cloned()
            .ok_or_else(|| anyhow!("{} has no `name:`; a Keystone deployment needs one", deployment_file.display()))?;

        let index_file = dir.join("omakai.toml");
        let index: Index = match std::fs::read_to_string(&index_file) {
            Ok(text) => toml::from_str(&text).unwrap_or_else(|e| {
                tracing::warn!("ignoring {}: {e}", index_file.display());
                Index::default()
            }),
            Err(_) => Index::default(),
        };

        let manifest = Some(dir.join("manifest.yaml")).filter(|p| p.is_file());
        let check_path = index.download.check_path.as_deref().map(|p| expand(p, dir));
        let download_command = index.download.command.filter(|c| !c.trim().is_empty());
        let weights = if download_command.is_some() {
            Weights::Command
        } else if ["model.hf", "model.source.repo", "model.source.type"].iter().any(|key| yaml.contains_key(*key)) {
            Weights::Keystone
        } else {
            yaml.get("model").map_or(Weights::Unknown, |model| Weights::ByHand(printable(model)))
        };
        // A recipe that was not written for Omakai has no index: its README's title, or
        // the comment that opens its deployment, is the best account of what it is.
        let description = index.description.map(|d| one_line(&d, MAX_DESCRIPTION_CHARS)).filter(|d| !d.is_empty()).or_else(|| title(dir, &text)).unwrap_or_default();
        Ok(Self {
            engine: yaml.get("engine").map(|e| printable(e)).filter(|e| !e.is_empty()),
            weights,
            api: yaml.get("api").map(|a| printable(a)).filter(|a| !a.is_empty() && a != "chat"),
            description,
            context_tokens: index.context_tokens.or_else(|| yaml.get("engine_config.context_length")?.parse().ok()),
            tokens_per_second: index.tokens_per_second,
            tool_call_score: index.tool_call_score,
            gpu_mib: index.gpu_mib.or_else(|| parse_mib(yaml.get("resources.gpu")?)),
            ram_mib: index.ram_mib.or_else(|| parse_mib(yaml.get("resources.ram")?)),
            download_mib: index.download_mib,
            optional: index.optional,
            download_command,
            check_path,
            name,
            dir: dir.to_path_buf(),
            source: source.to_string(),
            deployment_file,
            manifest,
        })
    }

    /// False only when the index names a `check_path` that does not exist yet. Without
    /// one Omakai cannot tell, and Keystone reports a missing model when it starts.
    pub fn downloaded(&self) -> bool {
        self.check_path.as_ref().is_none_or(|p| p.exists())
    }

    /// The download command that must be read and agreed to before it runs: one that
    /// did not ship with Omakai, for a model that is not there yet.
    pub fn unread_download(&self) -> Option<&str> {
        self.download_command.as_deref().filter(|_| self.source != "shipped" && !self.downloaded())
    }

    /// Said in place of running such a command where nobody can be shown it and asked.
    pub fn download_refusal(&self, command: &str) -> String {
        format!(
            "The model for {name} is not downloaded. Its recipe did not ship with Omakai and fetches the model with `{command}`, run in {dir}. Omakai runs such a command only after you have read it and agreed. Run `omakai model use {name}` in a terminal: it shows the command and asks.",
            name = self.name,
            dir = self.dir.display()
        )
    }

    /// The engine this recipe registers with Keystone before its first deploy, when it brings
    /// a `manifest.yaml`. The manifest is read once here; what is shown, compared and
    /// registered all come from these bytes.
    pub fn custom_engine(&self) -> Result<Option<CustomEngine>> {
        let Some(manifest) = &self.manifest else { return Ok(None) };
        let name = self
            .engine
            .clone()
            .ok_or_else(|| anyhow!("recipe {} has a manifest.yaml but no `engine:` in deployment.yaml to name the custom engine", self.name))?;
        let text = std::fs::read_to_string(manifest).with_context(|| format!("cannot read {}", manifest.display()))?;
        let environment = yaml_scalars(&text).get("environment").cloned().ok_or_else(|| {
            anyhow!("{} has no `environment:` (the directory holding llama-server), so the engine cannot be registered", manifest.display())
        })?;
        let executable = format!("{}/llama-server", environment.trim_end_matches('/'));
        let digest = engine_digest(&executable, &text);
        Ok(Some(CustomEngine { name, executable, manifest: manifest.clone(), text, digest }))
    }

    /// The custom engine that must be read and agreed to before it is registered: one from
    /// a recipe that did not ship with Omakai. Whether it would be registered at all (the
    /// deployment may exist already) is for the caller to tell.
    pub fn unread_engine(&self) -> Result<Option<CustomEngine>> {
        if self.source == "shipped" {
            return Ok(None);
        }
        self.custom_engine()
    }

    /// Said in place of registering such an engine where nobody can be shown it and asked.
    pub fn engine_refusal(&self, engine: &CustomEngine) -> String {
        format!(
            "{name} brings its own engine `{engine_name}`, which Keystone would register and run as the program {program} with the arguments in {manifest}. Its recipe did not ship with Omakai, so the engine is registered only after you have read it and agreed. Run `omakai model use {name}` in a terminal: it shows the engine and asks.",
            name = self.name,
            engine_name = engine.name,
            program = engine.executable,
            manifest = engine.manifest.display()
        )
    }

    /// The description with what a person must know about fetching the model after it.
    pub fn about(&self) -> String {
        match self.weights.note() {
            None => self.description.clone(),
            Some(note) if self.description.is_empty() => format!("{note}."),
            Some(note) => format!("{}. {note}.", self.description.trim_end_matches('.')),
        }
    }

    /// Why the recipe does not fit this machine, or `None` when it fits (or cannot be told).
    pub fn unfit_reason(&self, hw: &Hardware) -> Option<String> {
        // Omakai talks to a model through chat completions; one that only answers
        // decision requests cannot be the model in use, whatever the hardware.
        if let Some(api) = &self.api {
            return Some(format!("answers `{api}` requests, not chat"));
        }
        if let (Some(need), Some(have)) = (self.gpu_mib, hw.gpu_mib)
            && need > have
        {
            return Some(format!("needs {need} MiB of GPU memory, this machine has {have} MiB"));
        }
        if let (Some(need), Some(have)) = (self.ram_mib, hw.ram_mib)
            && need > have
        {
            return Some(format!("needs {need} MiB of RAM, this machine has {have} MiB"));
        }
        None
    }

    pub fn info(&self, hw: &Hardware, active: bool) -> RecipeInfo {
        RecipeInfo {
            name: self.name.clone(),
            description: self.about(),
            context_tokens: self.context_tokens,
            tokens_per_second: self.tokens_per_second,
            tool_call_score: self.tool_call_score.clone(),
            gpu_mib: self.gpu_mib,
            ram_mib: self.ram_mib,
            download_mib: self.download_mib,
            downloaded: self.downloaded(),
            active,
            unfit_reason: self.unfit_reason(hw),
            source: self.source.clone(),
            provider: "keystone".into(),
            recommended: false,
            optional: self.optional,
            needs_setup: None,
        }
    }
}

/// A custom engine a recipe registers with Keystone: a program Keystone runs with the
/// arguments its manifest gives.
#[derive(Debug, Clone, PartialEq)]
pub struct CustomEngine {
    /// The engine's name, `engine:` in deployment.yaml.
    pub name: String,
    /// The program registered, from the manifest's `environment:`.
    pub executable: String,
    pub manifest: PathBuf,
    /// The manifest as it was read.
    pub text: String,
    /// What a person agrees to: the SHA-256 of the program path and the manifest, so a
    /// manifest changed after the agreement is a different engine.
    pub digest: String,
}

/// The digest of a custom engine: its program path and its manifest, byte for byte.
pub fn engine_digest(executable: &str, manifest: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(executable.as_bytes());
    hasher.update([0u8]);
    hasher.update(manifest.as_bytes());
    hasher.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Every recipe, sorted by name. Search order, first name wins: the user's
/// (`config/recipes`), community (`data/recipes`), shipped (`share/recipes`), then `extra`
/// (`config.model.recipe_dirs`, listed as `user`). Recipes may sit a few levels down, so
/// a cloned recipe repo works as it is. A broken recipe is skipped with a warning.
pub fn discover(dirs: &Dirs, extra: &[PathBuf]) -> Vec<Recipe> {
    let mut roots = vec![(dirs.user_recipes(), "user"), (dirs.community_recipes(), "community"), (dirs.share.join("recipes"), "shipped")];
    roots.extend(extra.iter().map(|p| (p.clone(), "user")));
    let mut found: BTreeMap<String, Recipe> = BTreeMap::new();
    for (root, source) in roots {
        for dir in recipe_dirs(&root) {
            match Recipe::load(&dir, source) {
                Ok(recipe) => {
                    found.entry(recipe.name.clone()).or_insert(recipe);
                }
                Err(e) => tracing::warn!("skipping recipe in {}: {e:#}", dir.display()),
            }
        }
    }
    found.into_values().collect()
}

/// Directories under `root` (itself included, at most three levels down) that hold a
/// `deployment.yaml`, in sorted order.
pub fn recipe_dirs(root: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, depth: u32, out: &mut Vec<PathBuf>) {
        if dir.join("deployment.yaml").is_file() {
            out.push(dir.to_path_buf());
            return;
        }
        if depth == 0 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        let mut subs: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir() && !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.')))
            .collect();
        subs.sort();
        for sub in subs {
            walk(&sub, depth - 1, out);
        }
    }
    let mut out = vec![];
    walk(root, 3, &mut out);
    out
}

/// `7850MiB`, `13GiB`, `512M`, `2G` as MiB. Unknown units give `None`.
pub fn parse_mib(text: &str) -> Option<u32> {
    let text = text.trim();
    let split = text.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(text.len());
    let number: f64 = text[..split].parse().ok()?;
    let mib = match text[split..].trim().to_ascii_lowercase().as_str() {
        "mib" | "mi" | "m" => number,
        "gib" | "gi" | "g" => number * 1024.0,
        "mb" => number * 1e6 / 1048576.0,
        "gb" => number * 1e9 / 1048576.0,
        _ => return None,
    };
    Some(mib.round() as u32)
}

/// Text from a recipe as it may be printed: no control characters (a recipe from elsewhere
/// must not be able to move the cursor or recolour the terminal), one line, and cut where
/// a name or a title has long ended.
pub fn printable(text: &str) -> String {
    one_line(text, 160)
}

/// The longest description a recipe's index may give: a few sentences, as the shipped ones are.
const MAX_DESCRIPTION_CHARS: usize = 400;

fn one_line(text: &str, most: usize) -> String {
    let line: String = text.chars().map(|c| if c.is_whitespace() { ' ' } else { c }).filter(|c| !c.is_control()).collect();
    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(most) {
        Some((at, _)) => format!("{}...", line[..at].trim_end()),
        None => line,
    }
}

/// A text file of a recipe, read only when it is a plain file (never a link, which could
/// point anywhere) of a sane size.
pub fn read_text(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_TEXT_BYTES {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

/// What a recipe without an index says it is: the first heading or line of its README,
/// else the first line of the comment that opens its deployment.yaml.
fn title(dir: &Path, deployment: &str) -> Option<String> {
    let readme = read_text(&dir.join("README.md")).and_then(|text| {
        let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
        Some(printable(line.trim_start_matches('#')))
    });
    let comment = || {
        let line = deployment.lines().map(str::trim).find(|l| !l.is_empty())?;
        Some(printable(line.strip_prefix('#')?))
    };
    readme.filter(|t| !t.is_empty()).or_else(comment).filter(|t| !t.is_empty())
}

fn expand(path: &str, dir: &Path) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    let p = PathBuf::from(path);
    if p.is_absolute() { p } else { dir.join(p) }
}

/// The few scalars Omakai needs from a Keystone YAML file, keyed by dotted path
/// (`engine_config.context_length`, `resources.gpu`). Understands block maps, one-line
/// `{a: b}` maps, quotes and comments; list items are skipped. This is not a YAML parser:
/// Keystone validates the file itself, Omakai only reads names and sizes from it.
pub fn yaml_scalars(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut stack: Vec<(usize, String)> = vec![];
    for raw in text.lines() {
        let line = strip_comment(raw);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('-') {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        let Some((key, value)) = trimmed.split_once(':') else { continue };
        let (key, value) = (unquote(key.trim()), value.trim());
        while stack.last().is_some_and(|(i, _)| *i >= indent) {
            stack.pop();
        }
        let mut path: Vec<&str> = stack.iter().map(|(_, k)| k.as_str()).collect();
        path.push(&key);
        let dotted = path.join(".");
        if value.is_empty() {
            stack.push((indent, key));
        } else if let Some(inner) = value.strip_prefix('{').and_then(|v| v.strip_suffix('}')) {
            for pair in inner.split(',') {
                if let Some((k, v)) = pair.split_once(':') {
                    out.insert(format!("{dotted}.{}", unquote(k.trim())), unquote(v.trim()));
                }
            }
        } else if !value.starts_with('[') {
            out.insert(dotted, unquote(value));
        }
    }
    out
}

/// Cut a `#` comment: at the start of the line or after whitespace, outside quotes.
fn strip_comment(line: &str) -> &str {
    let mut quote: Option<char> = None;
    let mut prev_space = true;
    for (i, c) in line.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '#' && prev_space => return &line[..i],
            None => {}
        }
        prev_space = c.is_whitespace();
    }
    line
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    for q in ['"', '\''] {
        if s.len() >= 2 && s.starts_with(q) && s.ends_with(q) {
            return s[1..s.len() - 1].to_string();
        }
    }
    s.to_string()
}
