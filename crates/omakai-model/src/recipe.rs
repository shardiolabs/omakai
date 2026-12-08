//! Recipes: a CapyCTL `deployment.yaml` used as it is, optionally a `manifest.yaml`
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
}

impl Dirs {
    /// The real directories (`OMAKAI_*` overrides included).
    pub fn from_env() -> Self {
        use omakai_proto::paths;
        Self { config: paths::config_dir(), data: paths::data_dir(), share: paths::system_share_dir() }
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
    download: Download,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct Download {
    command: Option<String>,
    check_path: Option<String>,
}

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
    /// Shell command that fetches the model, run in the recipe directory.
    pub download_command: Option<String>,
    /// Exists once the model is downloaded. `~` and paths relative to the recipe directory work.
    pub check_path: Option<PathBuf>,
}

/// Recipe and engine identifiers are passed as CLI arguments to capyctl; disallow
/// leading dashes and path/whitespace characters.
fn valid_identifier(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(['.', '-'])
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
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
            .ok_or_else(|| anyhow!("{} has no `name:`; a CapyCTL deployment needs one", deployment_file.display()))?;
        if !valid_identifier(&name) {
            anyhow::bail!("{} has an invalid recipe `name: {name}`", deployment_file.display());
        }
        let engine = yaml.get("engine").cloned();
        if let Some(ref eng) = engine
            && !valid_identifier(eng)
        {
            anyhow::bail!("{} has an invalid `engine: {eng}`", deployment_file.display());
        }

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
        Ok(Self {
            engine,
            description: index.description.unwrap_or_default(),
            context_tokens: index.context_tokens.or_else(|| yaml.get("engine_config.context_length")?.parse().ok()),
            tokens_per_second: index.tokens_per_second,
            tool_call_score: index.tool_call_score,
            gpu_mib: index.gpu_mib.or_else(|| parse_mib(yaml.get("resources.gpu")?)),
            ram_mib: index.ram_mib.or_else(|| parse_mib(yaml.get("resources.ram")?)),
            download_mib: index.download_mib,
            download_command: index.download.command.filter(|c| !c.trim().is_empty()),
            check_path,
            name,
            dir: dir.to_path_buf(),
            source: source.to_string(),
            deployment_file,
            manifest,
        })
    }

    /// False only when the index names a `check_path` that does not exist yet. Without
    /// one Omakai cannot tell, and CapyCTL reports a missing model when it starts.
    pub fn downloaded(&self) -> bool {
        self.check_path.as_ref().is_none_or(|p| p.exists())
    }

    /// Why the recipe does not fit this machine, or `None` when it fits (or cannot be told).
    pub fn unfit_reason(&self, hw: &Hardware) -> Option<String> {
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
            description: self.description.clone(),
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
            provider: "capyctl".into(),
        }
    }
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

fn expand(path: &str, dir: &Path) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    let p = PathBuf::from(path);
    if p.is_absolute() { p } else { dir.join(p) }
}

/// The few scalars Omakai needs from a CapyCTL YAML file, keyed by dotted path
/// (`engine_config.context_length`, `resources.gpu`). Understands block maps, one-line
/// `{a: b}` maps, quotes and comments; list items are skipped. This is not a YAML parser:
/// CapyCTL validates the file itself, Omakai only reads names and sizes from it.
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
