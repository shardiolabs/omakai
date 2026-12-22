//! Writing a new recipe for a GGUF model on Hugging Face that Keystone fetches itself.
//!
//! The recipe is a llama.cpp deployment shaped like the 8 GB recipes Omakai ships, with
//! its memory chosen by a plain rule (see [`plan`]) instead of a measurement. It never
//! brings a download command or a custom engine, and its extra llama-server options come
//! from a fixed list of performance options: nothing that changes where the server
//! listens, what it loads or what it runs.

use crate::browse::safe_name;
use crate::recipe::{Dirs, Hardware, Recipe, discover};
use anyhow::{Context, Result, bail};
use std::path::PathBuf;

/// What a new recipe is asked to be.
#[derive(Debug, Clone, PartialEq)]
pub struct NewRecipe {
    pub name: String,
    /// `owner/repo` on Hugging Face.
    pub repo: String,
    /// The GGUF file in the repository; for a split model, its first part.
    pub file: String,
    /// The commit the file is pinned to.
    pub revision: String,
    /// The size of the weights: every part of a split model together.
    pub size_mib: u32,
    pub context_tokens: u32,
    /// How many layers keep their experts in RAM (`--n-cpu-moe`), for a mixture-of-experts
    /// model too large for the GPU. `None` lets the rule choose.
    pub cpu_moe_layers: Option<u32>,
    /// llama-server options from [`ALLOWED_OPTIONS`], as option and value words.
    pub extra_args: Vec<String>,
    pub description: Option<String>,
}

/// The written recipe's two files and the memory they state.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub deployment: String,
    pub index: String,
    pub gpu_mib: u32,
    pub ram_mib: u32,
    /// The `--n-cpu-moe` the deployment passes, when the weights do not fit the GPU.
    pub cpu_moe_layers: Option<u32>,
}

/// The default context and the range accepted.
pub const DEFAULT_CONTEXT: u32 = 32_768;
const CONTEXT_RANGE: std::ops::RangeInclusive<u32> = 4_096..=131_072;
/// GPU memory left to the desktop and the CUDA runtime. 8 GB less this is the 7 GiB the
/// shipped 8 GB recipes ask for.
const GPU_RESERVE_MIB: u32 = 1_024;
/// The llama.cpp compute buffers at a 2048/512 batch, on top of weights and cache.
const COMPUTE_MIB: u32 = 1_024;
/// RAM the server needs beyond the weights it holds there.
const RAM_OVERHEAD_MIB: u32 = 4_096;
/// `--n-cpu-moe` that keeps the experts of every layer in RAM: more than any model has.
pub const ALL_EXPERT_LAYERS: u32 = 999;
/// The longest description written into the index.
const MAX_DESCRIPTION: usize = 200;

/// The KV cache of one slot at q8_0, as these models use it: about 1 GiB for 32k tokens.
/// A rough figure, not a measurement; it errs on the large side for small models.
fn cache_mib(context_tokens: u32) -> u32 {
    (u64::from(context_tokens) * 1_024 / u64::from(DEFAULT_CONTEXT)) as u32
}

/// An option llama-server may be given in a written recipe, and what its value may be.
enum Value {
    None,
    Int(i64, i64),
    Float(f64, f64),
    OneOf(&'static [&'static str]),
}

const CACHE_TYPES: &[&str] = &["f16", "bf16", "q8_0", "q5_1", "q5_0", "q4_1", "q4_0", "iq4_nl"];

/// Performance options only. Everything else is refused: what listens where (`--host`,
/// `--port`), what is loaded (`--model`, `--model-url`, `--lora`, `--mmproj`), templates
/// from files, remote backends (`--rpc`) and anything that runs a program.
pub const ALLOWED_OPTIONS: [&str; 15] = [
    "--batch-size",
    "--ubatch-size",
    "--flash-attn",
    "--jinja",
    "--temp",
    "--top-p",
    "--top-k",
    "--min-p",
    "--cache-type-k",
    "--cache-type-v",
    "--reasoning-format",
    "--reasoning",
    "--reasoning-budget",
    "--threads",
    "--n-cpu-moe",
];

fn value_of(option: &str) -> Option<Value> {
    Some(match option {
        "--batch-size" | "--ubatch-size" => Value::Int(1, 8_192),
        "--flash-attn" => Value::OneOf(&["on", "off", "auto"]),
        "--jinja" => Value::None,
        "--temp" => Value::Float(0.0, 2.0),
        "--top-p" | "--min-p" => Value::Float(0.0, 1.0),
        "--top-k" => Value::Int(0, 1_000),
        "--cache-type-k" | "--cache-type-v" => Value::OneOf(CACHE_TYPES),
        "--reasoning-format" => Value::OneOf(&["none", "auto", "deepseek", "deepseek-legacy"]),
        "--reasoning" => Value::OneOf(&["on", "off", "auto"]),
        "--reasoning-budget" => Value::Int(-1, 100_000),
        "--threads" => Value::Int(1, 256),
        "--n-cpu-moe" => Value::Int(0, i64::from(ALL_EXPERT_LAYERS)),
        _ => return None,
    })
}

/// The options as (option, value) pairs, each checked against [`ALLOWED_OPTIONS`].
fn options(words: &[String]) -> Result<Vec<(String, Option<String>)>> {
    let mut out: Vec<(String, Option<String>)> = vec![];
    let mut words = words.iter().map(|w| w.trim());
    while let Some(word) = words.next() {
        let (option, inline) = match word.split_once('=') {
            Some((o, v)) => (o, Some(v.to_string())),
            None => (word, None),
        };
        let Some(kind) = value_of(option) else {
            bail!("`{option}` is not an option a written recipe may give llama-server. Allowed: {}.", ALLOWED_OPTIONS.join(", "));
        };
        let value = match kind {
            Value::None if inline.is_some() => bail!("`{option}` takes no value."),
            Value::None => None,
            _ => {
                let value = match inline {
                    Some(v) => v,
                    None => words.next().map(str::to_string).ok_or_else(|| anyhow::anyhow!("`{option}` needs a value."))?,
                };
                let good = match kind {
                    Value::Int(low, high) => value.parse::<i64>().is_ok_and(|n| (low..=high).contains(&n)),
                    Value::Float(low, high) => value.parse::<f64>().is_ok_and(|n| n.is_finite() && (low..=high).contains(&n)),
                    Value::OneOf(allowed) => allowed.contains(&value.as_str()),
                    Value::None => true,
                };
                if !good {
                    bail!("`{value}` is not a value `{option}` takes in a written recipe.");
                }
                Some(value)
            }
        };
        // Said twice, the later one counts, as llama-server reads it.
        out.retain(|(o, _)| o != option);
        out.push((option.to_string(), value));
    }
    Ok(out)
}

fn plain_part(part: &str) -> bool {
    !part.is_empty() && !part.starts_with('.') && part.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// `owner/repo`, each part plain.
pub fn valid_repo(repo: &str) -> bool {
    matches!(repo.split('/').collect::<Vec<_>>().as_slice(), [owner, name] if plain_part(owner) && plain_part(name))
}

/// A `.gguf` file in the repository: plain parts, no way out of it.
pub fn valid_file(file: &str) -> bool {
    file.ends_with(".gguf") && file.split('/').count() <= 3 && file.split('/').all(plain_part)
}

/// A full commit id.
pub fn valid_revision(revision: &str) -> bool {
    revision.len() == 40 && revision.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

/// Every part of a split GGUF (`name-00001-of-00003.gguf`), or the file alone.
pub fn parts(file: &str) -> Vec<String> {
    let Some(stem) = file.strip_suffix(".gguf") else { return vec![file.to_string()] };
    let Some((head, count)) = stem.rsplit_once("-of-") else { return vec![file.to_string()] };
    let Some((base, first)) = head.rsplit_once('-') else { return vec![file.to_string()] };
    let (Ok(1), Ok(total)) = (first.parse::<u32>(), count.parse::<u32>()) else { return vec![file.to_string()] };
    if first.len() != count.len() || !(2..=64).contains(&total) {
        return vec![file.to_string()];
    }
    let width = count.len();
    (1..=total).map(|n| format!("{base}-{n:0width$}-of-{count}.gguf")).collect()
}

/// Whether the name says the model is a mixture of experts (`35B-A3B`, `MoE`, `gpt-oss`),
/// the kind whose experts can be kept in RAM.
fn looks_moe(repo: &str, file: &str) -> bool {
    let text = format!("{repo}/{file}").to_ascii_lowercase();
    if text.contains("moe") || text.contains("gpt-oss") || text.contains("mixtral") {
        return true;
    }
    // An active-parameter mark: `a3b`, `a4b`, `a22b`, `a3.5b`, after a separator.
    let bytes = text.as_bytes();
    (1..bytes.len()).any(|i| {
        bytes[i] == b'a'
            && matches!(bytes[i - 1], b'-' | b'_' | b'.')
            && {
                let rest = &text[i + 1..];
                let digits = rest.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(rest.len());
                digits > 0 && rest[digits..].starts_with('b')
            }
    })
}

/// The recipe's files, from what is asked and what the machine has. The rule, also in
/// `docs/models.md`:
///
/// - The GPU budget is its memory less 1 GiB for the desktop and the runtime. A GPU Omakai
///   cannot measure is refused: a guess would not start.
/// - Weights, a KV cache of about 1 GiB per 32k tokens and 1 GiB of compute buffers that
///   fit the budget all go on the GPU, and RAM is asked for the overhead only.
/// - Otherwise a mixture-of-experts model keeps the experts of `cpu_moe_layers` layers in
///   RAM (every layer's when not given, the slowest and surest way), as the shipped
///   recipes do; it asks for the whole budget on the GPU and the weights plus 4 GiB of RAM.
/// - A dense model that does not fit, or one whose RAM need is more than the machine has,
///   is refused with the numbers.
pub fn plan(new: &NewRecipe, hw: &Hardware) -> Result<Plan> {
    if !safe_name(&new.name) || new.name.len() > 64 || new.name.chars().any(|c| c.is_ascii_uppercase()) {
        bail!("`{}` cannot be a recipe name: use lowercase letters, digits, `-`, `_` and `.`, at most 64, not starting with `.`.", new.name);
    }
    if !valid_repo(&new.repo) {
        bail!("`{}` is not a Hugging Face repository. Write it as owner/name, for example unsloth/Qwen3-8B-GGUF.", new.repo);
    }
    if !valid_file(&new.file) {
        bail!("`{}` is not a GGUF file name in a repository. Give the file as listed, ending in .gguf.", new.file);
    }
    if !valid_revision(&new.revision) {
        bail!("`{}` is not a commit id. Give the 40-character commit that recipe__hf_files shows, so the recipe is pinned.", new.revision);
    }
    if new.size_mib == 0 {
        bail!("The size of the weights is needed. recipe__hf_files shows it.");
    }
    if !CONTEXT_RANGE.contains(&new.context_tokens) {
        bail!("A context of {} tokens is not one a written recipe takes: give {} to {}.", new.context_tokens, CONTEXT_RANGE.start(), CONTEXT_RANGE.end());
    }
    let mut extra = options(&new.extra_args)?;
    if extra.iter().any(|(o, _)| o == "--n-cpu-moe") {
        bail!("Give the layers kept in RAM as cpu_moe_layers, not as --n-cpu-moe.");
    }
    let Some(gpu) = hw.gpu_mib else {
        bail!("Omakai cannot tell how much GPU memory this machine has (nvidia-smi did not answer), so it cannot size a recipe that would start. Pick a measured one with recipe__browse instead.");
    };
    let budget = gpu.saturating_sub(GPU_RESERVE_MIB);
    let whole = new.size_mib + cache_mib(new.context_tokens) + COMPUTE_MIB;
    let (gpu_mib, ram_mib, cpu_moe) = if whole <= budget && new.cpu_moe_layers.is_none_or(|n| n == 0) {
        (whole, RAM_OVERHEAD_MIB, None)
    } else if new.cpu_moe_layers.is_some_and(|n| n > 0) || looks_moe(&new.repo, &new.file) {
        let layers = new.cpu_moe_layers.filter(|n| *n > 0).unwrap_or(ALL_EXPERT_LAYERS).min(ALL_EXPERT_LAYERS);
        (budget, new.size_mib + RAM_OVERHEAD_MIB, Some(layers))
    } else {
        bail!(
            "{} does not fit: its weights ({} MiB), a {}-token cache and the buffers need about {whole} MiB of GPU memory, and this machine has {budget} MiB to give. It does not look like a mixture-of-experts model, whose experts could stay in RAM. Pick a smaller file (a lower quantization) or a measured recipe with recipe__browse.",
            new.file,
            new.size_mib,
            new.context_tokens
        );
    };
    if let Some(have) = hw.ram_mib
        && ram_mib > have
    {
        bail!("{} does not fit: it needs about {ram_mib} MiB of RAM and this machine has {have} MiB. Pick a smaller file (a lower quantization).", new.file);
    }

    let mut args: Vec<(String, Option<String>)> = vec![];
    if let Some(layers) = cpu_moe {
        args.push(("--n-cpu-moe".into(), Some(layers.to_string())));
    }
    for (option, value) in [("--batch-size", Some("2048")), ("--ubatch-size", Some("512")), ("--flash-attn", Some("on")), ("--jinja", None)] {
        if !extra.iter().any(|(o, _)| o == option) {
            args.push((option.into(), value.map(str::to_string)));
        }
    }
    args.append(&mut extra);
    let cache_set = args.iter().any(|(o, _)| o.starts_with("--cache-type-"));

    let files = parts(&new.file);
    let mut yaml = format!(
        "# Written by Omakai (recipe__create) for {repo}/{file}. Not measured: the memory below\n# comes from a rule (see Omakai's docs/models.md), not from a run on this machine.\nschema_version: 1\nkind: deployment\nname: {name}\nengine: llamacpp\nmodel:\n  source:\n    type: huggingface\n    repo: {repo}\n    revision: {revision}\n    files:\n",
        repo = new.repo,
        file = new.file,
        name = new.name,
        revision = new.revision
    );
    for part in &files {
        yaml.push_str(&format!("      - {part}\n"));
    }
    yaml.push_str(&format!(
        "residency: restart_only\ndevices: [{{id: gpu0}}]\nresources: {{gpu: {gpu_mib}MiB, ram: {ram_mib}MiB}}\nengine_config:\n  context_length: {}\n  max_concurrent_requests: 1\n",
        new.context_tokens
    ));
    if !cache_set {
        yaml.push_str("  kv_cache_dtype: q8_0\n");
    }
    yaml.push_str(&format!("  llamacpp:\n    gguf_file: {}\n  accept_extra_args: true\n  extra_args:\n", new.file));
    for (option, value) in &args {
        yaml.push_str(&format!("    - {option}\n"));
        if let Some(value) = value {
            yaml.push_str(&format!("    - \"{value}\"\n"));
        }
    }

    let about = new.description.as_deref().map(crate::recipe::printable).filter(|d| !d.is_empty()).unwrap_or_else(|| format!("{} from {}", new.file, new.repo));
    let about: String = about.chars().take(MAX_DESCRIPTION).collect();
    let mut index = toml::Table::new();
    index.insert("description".into(), toml::Value::String(format!("{}. Written by Omakai, not measured.", about.trim_end_matches('.'))));
    index.insert("context_tokens".into(), toml::Value::Integer(i64::from(new.context_tokens)));
    index.insert("gpu_mib".into(), toml::Value::Integer(i64::from(gpu_mib)));
    index.insert("ram_mib".into(), toml::Value::Integer(i64::from(ram_mib)));
    index.insert("download_mib".into(), toml::Value::Integer(i64::from(new.size_mib)));
    // Never the one Omakai suggests or starts by itself; `recommended` takes only shipped
    // recipes anyway, and this says so in the file too.
    index.insert("optional".into(), toml::Value::Boolean(true));
    let index = format!("# Written by Omakai (recipe__create). No tool-call score: it was never measured.\n{index}");
    Ok(Plan { deployment: yaml, index, gpu_mib, ram_mib, cpu_moe_layers: cpu_moe })
}

/// Where a new recipe of this name would go, or why it cannot: the name must be new to
/// every recipe Omakai knows (the user's, community, shipped and extra directories).
pub fn destination(dirs: &Dirs, extra: &[PathBuf], name: &str) -> Result<PathBuf> {
    if let Some(there) = discover(dirs, extra).into_iter().find(|r| r.name == name) {
        bail!(
            "A {} recipe named {name} is already there, in {}. Choose another name; a written recipe never replaces one.",
            there.source,
            there.dir.display()
        );
    }
    let dest = dirs.user_recipes().join(name);
    if std::fs::symlink_metadata(&dest).is_ok() {
        bail!("{} already exists. Choose another name.", dest.display());
    }
    Ok(dest)
}

/// Write the planned recipe into the user's recipes, whole or not at all, and read it
/// back as a recipe.
pub fn write(dirs: &Dirs, extra: &[PathBuf], name: &str, plan: &Plan) -> Result<Recipe> {
    let dest = destination(dirs, extra, name)?;
    let into = dirs.user_recipes();
    std::fs::create_dir_all(&into).with_context(|| format!("cannot create {}", into.display()))?;
    // Under a name recipes are never looked for in, until it is whole.
    let staging = into.join(format!(".writing-{name}"));
    let _ = std::fs::remove_dir_all(&staging);
    let written = std::fs::create_dir(&staging)
        .and_then(|()| std::fs::write(staging.join("deployment.yaml"), &plan.deployment))
        .and_then(|()| std::fs::write(staging.join("omakai.toml"), &plan.index))
        .with_context(|| format!("cannot write {}", staging.display()))
        .and_then(|()| Recipe::load(&staging, "user"))
        .and_then(|recipe| {
            if recipe.name != name {
                bail!("the written deployment names `{}`, not `{name}`", recipe.name);
            }
            std::fs::rename(&staging, &dest).with_context(|| format!("cannot write {}", dest.display()))
        });
    if let Err(e) = written {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(e.context(format!("the recipe {name} was not written")));
    }
    Recipe::load(&dest, "user")
}
