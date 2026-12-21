//! Deferred tools for the local models CapyCTL runs: look at what runs and what fits
//! (`capyctl__status`), find recipes (`recipe__browse`), add them (`recipe__add`), write
//! one for a model on Hugging Face (`recipe__hf_files`, `recipe__create`) and switch to a
//! model after the current answer (`model__use`).
//!
//! The same rules hold as for the other self tools: every change asks the person (never
//! auto mode's decision model) and refuses unattended and in a read-only channel. What
//! comes from a repository or from Hugging Face is untrusted text. Nothing here switches
//! the model inside a turn: `model__use` records the switch, and the daemon runs it once
//! the answer has ended (`crate::switch`).

use crate::self_tools::{OUTPUT_CAP_BYTES, ask_person, cap_text, refused_here};
use crate::switch::Switches;
use async_trait::async_trait;
use omakai_core::{Config, ModelManager, QUESTION_TEXT_CHARS, RiskDecision, Tool, ToolCtx, ToolOutput, ToolSpec, excerpt};
use omakai_model::browse::{self, Machine};
use omakai_model::capyctl::Capyctl;
use omakai_model::create::{self, NewRecipe};
use omakai_model::recipe::{Dirs, Hardware, Recipe, Weights, discover};
use omakai_proto::RecipeInfo;
use serde_json::{Value, json};
use std::sync::{Arc, OnceLock};

/// The most recipes a browse lists. The rest are counted.
const MAX_BROWSE_ROWS: usize = 30;
/// The most recipes added in one call.
const MAX_ADD_NAMES: usize = 5;

pub(crate) struct LocalDeps {
    pub config: Config,
    pub models: Arc<dyn ModelManager>,
    pub switches: Arc<Switches>,
    pub dirs: Dirs,
    /// What the machine has, learned once when the daemon starts. Unknown until then.
    pub hardware: Arc<OnceLock<Hardware>>,
    pub hf_base: String,
    pub nvidia_smi: String,
}

impl LocalDeps {
    fn hardware(&self) -> Hardware {
        self.hardware.get().copied().unwrap_or_default()
    }

    fn capyctl(&self) -> Capyctl {
        Capyctl::new(&self.config.capyctl)
    }

    fn recipes(&self) -> Vec<Recipe> {
        discover(&self.dirs, &self.config.model.recipe_dirs)
    }

    fn recipe(&self, name: &str) -> Option<Recipe> {
        let plain = name.strip_prefix("capyctl:").unwrap_or(name);
        self.recipes().into_iter().find(|r| r.name == plain)
    }
}

pub(crate) fn tools(deps: Arc<LocalDeps>) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(CapyctlStatusTool(deps.clone())),
        Arc::new(RecipeBrowseTool(deps.clone())),
        Arc::new(RecipeAddTool(deps.clone())),
        Arc::new(RecipeHfFilesTool(deps.clone())),
        Arc::new(RecipeCreateTool(deps.clone())),
        Arc::new(ModelUseTool(deps)),
    ]
}

fn gb(mib: u32) -> String {
    format!("{:.1} GB", f64::from(mib) * 1_048_576.0 / 1e9)
}

fn plain_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 128 && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '/'))
}

// ---------------------------------------------------------------------------------------
// model__use
// ---------------------------------------------------------------------------------------

struct ModelUseTool(Arc<LocalDeps>);

impl ModelUseTool {
    /// Where the model comes from, how much it downloads and whether Omakai measured it:
    /// what the person approves.
    fn about(&self, name: &str) -> String {
        let Some(recipe) = self.0.recipe(name) else {
            return format!("model use {name}: switch to it after this answer");
        };
        let program = self.0.capyctl().program().name();
        let download = match (&recipe.weights, recipe.downloaded(), recipe.download_mib) {
            (Weights::Capyctl, _, Some(mib)) => format!("{program} downloads about {} on its first start unless it has it", gb(mib)),
            (Weights::Capyctl, _, None) => format!("{program} downloads it on its first start unless it has it"),
            (_, true, _) => "already downloaded".to_string(),
            (_, false, Some(mib)) => format!("downloads about {}", gb(mib)),
            (_, false, None) => "downloads its model first".to_string(),
        };
        let measured = match (&recipe.tool_call_score, recipe.source.as_str()) {
            (Some(score), "shipped") => format!("measured by Omakai (tool calls {score})"),
            _ => "not measured by Omakai".to_string(),
        };
        format!("model use {}: a {} recipe, {download}, {measured}; switches after this answer", recipe.name, recipe.source)
    }

    /// Why `row` cannot be switched to from a chat, with what to do instead.
    async fn refusal(&self, row: &RecipeInfo) -> Option<String> {
        if let Some(why) = &row.unfit_reason {
            return Some(format!("Not switched: {} does not fit this machine: it {why}. Do not pick it; choose one that fits (model__list).", row.name));
        }
        if let Some(waits) = &row.needs_setup {
            return Some(format!("Not switched: {} {waits}. Tell the user to run `omakai model setup` in a terminal first.", row.name));
        }
        let recipe = (row.provider == "capyctl").then(|| self.0.recipe(&row.name)).flatten()?;
        if let Some(command) = recipe.unread_download() {
            return Some(format!("Not switched. {} Tell the user exactly that.", recipe.download_refusal(command)));
        }
        if let Ok(Some(engine)) = recipe.unread_engine() {
            let deployed = self.0.capyctl().list().await.is_ok_and(|known| known.iter().any(|d| d.name == recipe.name));
            if !deployed {
                return Some(format!("Not switched. {} Tell the user exactly that.", recipe.engine_refusal(&engine)));
            }
        }
        None
    }
}

#[async_trait]
impl Tool for ModelUseTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "model__use".into(),
            description: "Switch Omakai to another model AFTER your current answer ends (never during it). Give a name from model__list that fits. If the new model cannot call tools, the current one comes back.".into(),
            parameters: json!({
                "type": "object",
                "properties": { "name": { "type": "string", "description": "The model's name as model__list shows it" } },
                "required": ["name"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if !plain_name(name) {
            return RiskDecision::deny(format!("model use {name}"), "Give a model name as model__list shows it.");
        }
        // What the recipe file alone settles is refused before anyone is asked, so nobody
        // approves a switch that cannot happen. The rest is checked when it is called.
        if let Some(recipe) = self.0.recipe(name) {
            if let Some(why) = recipe.unfit_reason(&self.0.hardware()) {
                return RiskDecision::deny(format!("model use {name}"), format!("{} does not fit this machine: it {why}. Choose one that fits (model__list).", recipe.name));
            }
            if let Some(command) = recipe.unread_download() {
                return RiskDecision::deny(format!("model use {name}"), recipe.download_refusal(command));
            }
        }
        ask_person(self.about(name), "it replaces the model that answers, once this answer ends")
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        if let Some(refusal) = refused_here(ctx, "model__use") {
            return refusal;
        }
        if self.0.switches.refuses(&ctx.session) {
            return ToolOutput::error(
                "Not run: this conversation was just switched to a new model, and a switch does not ask for another by itself. Do not retry; tell the user which model runs now and that they can ask again.",
            );
        }
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        let rows = match self.0.models.list().await {
            Ok(rows) => rows,
            Err(e) => return ToolOutput::error(format!("cannot list models: {e:#}")),
        };
        let plain = name.strip_prefix("capyctl:").unwrap_or(name);
        let Some(row) = rows.iter().find(|r| r.name == name || (r.provider == "capyctl" && r.name == plain)) else {
            let names: Vec<&str> = rows.iter().filter(|r| r.unfit_reason.is_none()).map(|r| r.name.as_str()).collect();
            return ToolOutput::error(format!("There is no model named `{name}`. Models that fit: {}.", if names.is_empty() { "none".into() } else { names.join(", ") }));
        };
        if row.active {
            return ToolOutput::ok(format!("{} is already the model in use. Nothing to switch.", row.name));
        }
        if let Some(refusal) = self.refusal(row).await {
            return ToolOutput::error(refusal);
        }
        let replaced = self.0.switches.request(&ctx.session, &row.name);
        tracing::info!(model = %row.name, replaced = ?replaced.map(|p| p.recipe), "switch asked for, to run after the turn");
        let download = match self.0.recipe(&row.name) {
            Some(recipe) if recipe.weights == Weights::Capyctl => {
                let size = recipe.download_mib.map(|m| format!(" (about {})", gb(m))).unwrap_or_default();
                format!(" {} downloads the model{size} on its first start if it is not there, which can take a long while.", self.0.capyctl().program().name())
            }
            Some(recipe) if !recipe.downloaded() => recipe.download_mib.map(|m| format!(" The download is about {}.", gb(m))).unwrap_or_default(),
            _ => String::new(),
        };
        ToolOutput::ok(format!(
            "Switching to {} after this answer.{download} If the new model cannot call tools, the current one comes back. Tell the user the switch happens when this answer ends; do not say it already happened.",
            row.name
        ))
    }
}

// ---------------------------------------------------------------------------------------
// recipe__browse & recipe__add
// ---------------------------------------------------------------------------------------

struct RecipeBrowseTool(Arc<LocalDeps>);

async fn machine(deps: &LocalDeps) -> Machine {
    let capyctl = deps.capyctl();
    let missing = capyctl.missing().await;
    let engines = if missing.is_none() { capyctl.engines().await } else { None };
    Machine {
        hardware: deps.hardware(),
        capyctl: missing,
        program: capyctl.program(),
        engines,
        have: deps.recipes().into_iter().map(|r| r.name).collect(),
    }
}

#[async_trait]
impl Tool for RecipeBrowseTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "recipe__browse".into(),
            description: "List model recipes in a recipe repository (default: the Keystone recipes), those that fit this machine first. Read-only. None is measured by Omakai.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "source": { "type": "string", "description": "A git URL or directory of recipes (default: the Keystone recipes repository)" },
                    "engine": { "type": "string", "description": "Only this engine, for example llamacpp" },
                    "match": { "type": "string", "description": "A word in the name, engine or description" }
                },
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        let text = |key: &str| args.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
        let mut summary = format!("recipe browse {}", text("source").unwrap_or(browse::DEFAULT_SOURCE));
        for key in ["engine", "match"] {
            if let Some(value) = text(key) {
                summary.push_str(&format!(" {key} {value}"));
            }
        }
        RiskDecision::read_only(summary)
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(true)
    }

    async fn call(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let text = |key: &str| args.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        let source = text("source").unwrap_or_else(|| browse::DEFAULT_SOURCE.to_string());
        let checkout = match browse::open(&self.0.dirs, &source).await {
            Ok(checkout) => checkout,
            Err(e) => return ToolOutput::error(format!("cannot look at {source}: {e:#}")),
        };
        let found = browse::scan(&checkout.root, "community");
        let machine = machine(&self.0).await;
        let mut rows = browse::filter(browse::rows(&found, &machine), text("engine").as_deref(), text("match").as_deref());
        // Those that fit and lack nothing first, then those that lack something; the ones
        // that do not fit are only counted, so none is picked by mistake.
        rows.sort_by_key(|r| (r.info.unfit_reason.is_some(), r.info.needs_setup.is_some(), r.in_list));
        let unfit = rows.iter().filter(|r| r.info.unfit_reason.is_some()).count();
        let fitting: Vec<_> = rows.iter().filter(|r| r.info.unfit_reason.is_none()).collect();
        let mut lines = vec![format!("Recipes in {source}. None is measured by Omakai. Add one with recipe__add.")];
        if let Some(note) = &checkout.note {
            lines.push(note.clone());
        }
        for row in fitting.iter().take(MAX_BROWSE_ROWS) {
            let info = &row.info;
            let ctx = info.context_tokens.map_or("ctx ?".into(), |t| format!("{}k ctx", t / 1000));
            let memory = match (info.gpu_mib, info.ram_mib) {
                (Some(g), Some(r)) => format!("{} GPU, {} RAM", gb(g), gb(r)),
                (Some(g), None) => format!("{} GPU", gb(g)),
                _ => "memory not stated".into(),
            };
            let state = if row.in_list {
                "already in the model list".to_string()
            } else if let Some(lacks) = &info.needs_setup {
                lacks.clone()
            } else {
                "fits, can be added".to_string()
            };
            let about: String = info.description.chars().take(160).collect();
            lines.push(format!("- {} [{}] {ctx}, {memory}, {state}. {about}", info.name, row.engine.as_deref().unwrap_or("?")));
        }
        if fitting.len() > MAX_BROWSE_ROWS {
            lines.push(format!("{} more fit; narrow with `match` or `engine`.", fitting.len() - MAX_BROWSE_ROWS));
        }
        if fitting.is_empty() {
            lines.push("No recipe here fits this machine.".into());
        }
        if unfit > 0 {
            lines.push(format!("{unfit} more do not fit this machine and are not listed: never suggest those."));
        }
        ToolOutput::ok(cap_text(&lines.join("\n"), OUTPUT_CAP_BYTES / 2)).with_untrusted(true)
    }
}

struct RecipeAddTool(Arc<LocalDeps>);

fn add_args(args: &Value) -> Result<(String, Vec<String>), String> {
    let source = args.get("source").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).unwrap_or(browse::DEFAULT_SOURCE).to_string();
    let names: Vec<String> = args.get("names").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(|s| s.trim().to_string()).collect()).unwrap_or_default();
    if names.is_empty() {
        return Err("Name the recipes to add (`names`), as recipe__browse lists them. A whole repository is never added.".into());
    }
    if names.len() > MAX_ADD_NAMES {
        return Err(format!("Add at most {MAX_ADD_NAMES} recipes at a time."));
    }
    if let Some(bad) = names.iter().find(|n| !plain_name(n) || n.contains("..")) {
        return Err(format!("`{bad}` is not a recipe name as recipe__browse lists it."));
    }
    if browse::place(&source).is_err() {
        return Err(format!("`{source}` is not a git URL or a directory of recipes."));
    }
    Ok((source, names))
}

#[async_trait]
impl Tool for RecipeAddTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "recipe__add".into(),
            description: "Add named recipes from a recipe repository to the model list (default repository: the Keystone recipes). Runs nothing from it. Use names from recipe__browse.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "source": { "type": "string", "description": "A git URL or directory of recipes (default: the Keystone recipes repository)" },
                    "names": { "type": "array", "items": { "type": "string" }, "description": "The recipes to add, as recipe__browse lists them" }
                },
                "required": ["names"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        match add_args(args) {
            Err(why) => RiskDecision::deny("recipe add", why),
            Ok((source, names)) => ask_person(
                format!("recipe add from {source}: {} (not measured by Omakai; nothing from it is run now)", names.join(", ")),
                "it adds recipes from elsewhere to the model list",
            ),
        }
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        if let Some(refusal) = refused_here(ctx, "recipe__add") {
            return refusal;
        }
        let (source, names) = match add_args(&args) {
            Ok(parts) => parts,
            Err(why) => return ToolOutput::error(why),
        };
        let added = match browse::add(&self.0.dirs, &source, &names, false).await {
            Ok(added) => added,
            Err(e) => return ToolOutput::error(format!("Nothing was added: {e:#}")),
        };
        let machine = machine(&self.0).await;
        let mut lines = vec![];
        for recipe in &added {
            lines.push(format!("Added {} (not measured by Omakai).", recipe.name));
            lines.extend(browse::next_steps(recipe, &machine).into_iter().map(|step| {
                let step = step.replace(&format!("Use it with: omakai model use {}", recipe.name), &format!("Switch to it after this answer with model__use {}.", recipe.name));
                format!("  {step}")
            }));
        }
        // The steps quote the recipe's own words.
        ToolOutput::ok(cap_text(&lines.join("\n"), OUTPUT_CAP_BYTES / 2)).with_untrusted(true)
    }
}

// ---------------------------------------------------------------------------------------
// recipe__hf_files & recipe__create
// ---------------------------------------------------------------------------------------

struct RecipeHfFilesTool(Arc<LocalDeps>);

#[async_trait]
impl Tool for RecipeHfFilesTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "recipe__hf_files".into(),
            description: "List the GGUF files of a Hugging Face repository with sizes and the commit, to write a recipe with recipe__create. Read-only.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "repo": { "type": "string", "description": "owner/name on Hugging Face" },
                    "revision": { "type": "string", "description": "A 40-character commit (default: the newest)" }
                },
                "required": ["repo"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        let repo = args.get("repo").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if !create::valid_repo(repo) {
            return RiskDecision::deny(format!("recipe hf files {repo}"), "Give the repository as owner/name.");
        }
        RiskDecision::read_only(format!("recipe hf files {repo}"))
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(true)
    }

    async fn call(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let repo = args.get("repo").and_then(Value::as_str).map(str::trim).unwrap_or("");
        let revision = args.get("revision").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
        let listing = match omakai_model::hf::gguf_files(&self.0.hf_base, repo, revision).await {
            Ok(listing) => listing,
            Err(e) => return ToolOutput::error(format!("{e:#}")),
        };
        if listing.files.is_empty() {
            return ToolOutput::ok(format!("{repo} at {} has no GGUF file. Look for a repository whose name ends in -GGUF.", listing.revision)).with_untrusted(true);
        }
        let budget = self.0.hardware().gpu_mib.map(|g| g.saturating_sub(1024));
        let mut lines = vec![format!("{repo} at commit {}. GGUF files:", listing.revision)];
        for (file, mib) in &listing.files {
            // A split model's other parts are part of its first one.
            if create::parts(file).first() != Some(file) {
                continue;
            }
            let size = listing.size_mib(file).unwrap_or(*mib);
            let fits = match budget {
                Some(b) if size + 2048 <= b => ", fits the GPU whole",
                Some(_) => ", larger than the GPU",
                None => "",
            };
            lines.push(format!("- {file}: size_gb {:.2}{fits}", f64::from(size) / 1024.0));
        }
        if listing.more > 0 {
            lines.push(format!("{} more files are not listed.", listing.more));
        }
        lines.push("Write a recipe with recipe__create, giving this commit as revision and the file's size_gb.".into());
        ToolOutput::ok(cap_text(&lines.join("\n"), OUTPUT_CAP_BYTES / 2)).with_untrusted(true)
    }
}

struct RecipeCreateTool(Arc<LocalDeps>);

impl RecipeCreateTool {
    fn new_recipe(args: &Value) -> Result<NewRecipe, String> {
        let text = |key: &str| args.get(key).and_then(Value::as_str).map(str::trim).unwrap_or("").to_string();
        if let Some(engine) = args.get("engine").and_then(Value::as_str).map(str::trim).filter(|e| !e.is_empty() && *e != "llamacpp") {
            return Err(format!("Only `llamacpp` recipes can be written, not `{engine}`: the deployment written is llama.cpp's. Find a recipe for another engine with recipe__browse."));
        }
        let size_gb = args.get("size_gb").and_then(Value::as_f64).filter(|g| g.is_finite() && *g > 0.0 && *g < 1024.0).ok_or("Give size_gb, the file's size as recipe__hf_files shows it.")?;
        let small = |key: &str| args.get(key).and_then(Value::as_u64).map(|n| n.min(u64::from(u32::MAX)) as u32);
        let extra_args = match args.get("extra_args") {
            None | Some(Value::Null) => vec![],
            Some(Value::Array(items)) => items.iter().map(|v| v.as_str().map(str::to_string).ok_or("extra_args holds words only")).collect::<Result<_, _>>()?,
            Some(_) => return Err("extra_args is a list of words, for example [\"--temp\", \"0.7\"].".into()),
        };
        Ok(NewRecipe {
            name: text("name"),
            repo: text("hf_repo"),
            file: text("file"),
            revision: text("revision"),
            size_mib: (size_gb * 1024.0).ceil() as u32,
            context_tokens: small("context_tokens").unwrap_or(create::DEFAULT_CONTEXT),
            cpu_moe_layers: small("cpu_moe_layers"),
            extra_args,
            description: args.get("description").and_then(Value::as_str).map(str::to_string),
        })
    }

    /// The recipe as it would be written, or why not.
    fn plan(&self, args: &Value) -> Result<(NewRecipe, create::Plan, std::path::PathBuf), String> {
        let new = Self::new_recipe(args)?;
        let plan = create::plan(&new, &self.0.hardware()).map_err(|e| format!("{e:#}"))?;
        let dest = create::destination(&self.0.dirs, &self.0.config.model.recipe_dirs, &new.name).map_err(|e| format!("{e:#}"))?;
        Ok((new, plan, dest))
    }
}

#[async_trait]
impl Tool for RecipeCreateTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "recipe__create".into(),
            description: "Write a new llama.cpp recipe for a GGUF model on Hugging Face, sized for this machine and not measured. Get revision and size_gb from recipe__hf_files first.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "New recipe name: lowercase letters, digits, - _ ." },
                    "hf_repo": { "type": "string", "description": "owner/name on Hugging Face" },
                    "file": { "type": "string", "description": "The .gguf file (the first part of a split model)" },
                    "revision": { "type": "string", "description": "The 40-character commit from recipe__hf_files" },
                    "size_gb": { "type": "number", "description": "The file's size_gb from recipe__hf_files" },
                    "context_tokens": { "type": "integer", "description": "Context size (default 32768)" },
                    "cpu_moe_layers": { "type": "integer", "description": "Mixture-of-experts only: layers whose experts stay in RAM (default: all, when it does not fit the GPU)" },
                    "extra_args": { "type": "array", "items": { "type": "string" }, "description": "Optional llama-server performance options, e.g. [\"--temp\", \"0.7\"]" },
                    "description": { "type": "string", "description": "One short sentence about the model" }
                },
                "required": ["name", "hf_repo", "file", "revision", "size_gb"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        match self.plan(args) {
            Err(why) => RiskDecision::deny(format!("recipe create {name}"), why),
            Ok((_, plan, dest)) => ask_person(
                format!(
                    "recipe create {name}: writes {} (not measured by Omakai; nothing is downloaded or started now):\n{}",
                    dest.join("deployment.yaml").display(),
                    excerpt(&plan.deployment, QUESTION_TEXT_CHARS)
                ),
                format!("it adds a model recipe that {} would download and run", self.0.capyctl().program().name()),
            ),
        }
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        if let Some(refusal) = refused_here(ctx, "recipe__create") {
            return refusal;
        }
        let (new, plan, _) = match self.plan(&args) {
            Ok(parts) => parts,
            Err(why) => return ToolOutput::error(format!("Not written: {why}")),
        };
        let capyctl = self.0.capyctl();
        let program = capyctl.program().name();
        // Keystone keeps a deployment by name: one of the same name would be used in its place.
        if capyctl.list().await.is_ok_and(|known| known.iter().any(|d| d.name == new.name)) {
            return ToolOutput::error(format!("Not written: {program} already has a deployment named {}. Choose another name.", new.name));
        }
        let recipe = match create::write(&self.0.dirs, &self.0.config.model.recipe_dirs, &new.name, &plan) {
            Ok(recipe) => recipe,
            Err(e) => return ToolOutput::error(format!("{e:#}")),
        };
        match capyctl.validate(&recipe.deployment_file).await {
            Ok(None) => {}
            Ok(Some(why)) => {
                let _ = std::fs::remove_dir_all(&recipe.dir);
                return ToolOutput::error(format!("Not written: {program} refused the deployment:\n{why}"));
            }
            Err(e) => tracing::debug!("could not ask {program} to check {}: {e:#}", recipe.name),
        }
        let offload = plan.cpu_moe_layers.map_or(String::new(), |n| format!(" The experts of {n} layers stay in RAM, so it is slower than a model that fits the GPU."));
        ToolOutput::ok(format!(
            "Wrote the recipe {name} in {dir}: {gpu} MiB of GPU and {ram} MiB of RAM by Omakai's rule, not measured.{offload} {program} downloads about {size} the first time it starts. To switch to it after this answer, call model__use with name {name}; if it cannot call tools, the current model comes back.",
            name = recipe.name,
            dir = recipe.dir.display(),
            gpu = plan.gpu_mib,
            ram = plan.ram_mib,
            size = gb(new.size_mib)
        ))
    }
}

// ---------------------------------------------------------------------------------------
// capyctl__status
// ---------------------------------------------------------------------------------------

struct CapyctlStatusTool(Arc<LocalDeps>);

/// GPU memory used and total, in MiB, from `nvidia-smi`, when it answers.
async fn gpu_memory(nvidia_smi: &str) -> Option<(u32, u32)> {
    let out = tokio::process::Command::new(nvidia_smi)
        .args(["--query-gpu=memory.used,memory.total", "--format=csv,noheader,nounits"])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(std::time::Duration::from_secs(5), out).await.ok()?.ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().next()?;
    let (used, total) = line.split_once(',')?;
    Some((used.trim().parse().ok()?, total.trim().parse().ok()?))
}

#[async_trait]
impl Tool for CapyctlStatusTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "capyctl__status".into(),
            description: "Show Keystone (formerly CapyCTL), the program that runs local models: version, whether its server answers, engines, deployments and their states, GPU memory. Read-only.".into(),
            parameters: json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        }
    }

    fn risk(&self, _args: &Value) -> RiskDecision {
        RiskDecision::read_only("capyctl status")
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, _args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let capyctl = self.0.capyctl();
        let program = capyctl.program().name();
        let mut lines = vec![];
        let gpu = gpu_memory(&self.0.nvidia_smi).await;
        let gpu_line = gpu.map_or("GPU memory: unknown (nvidia-smi did not answer)".to_string(), |(used, total)| format!("GPU memory: {used} MiB used of {total} MiB"));
        match capyctl.version().await {
            None => {
                lines.push("Keystone (formerly CapyCTL): not installed (or it does not answer). Tell the user to run `omakai model setup` in a terminal.".into());
                lines.push(gpu_line);
                return ToolOutput::ok(lines.join("\n"));
            }
            Some(version) => lines.push(format!("{program}: {version}")),
        }
        match capyctl.list().await {
            Err(e) if omakai_model::provider::is_server_down(&e) => {
                lines.push("Server: not running. Tell the user to run `omakai model setup` in a terminal.".into());
            }
            Err(e) => lines.push(format!("Server: did not answer ({})", e.to_string().lines().next().unwrap_or_default())),
            Ok(deployments) => {
                lines.push("Server: running".into());
                match capyctl.engines().await {
                    Some(engines) if !engines.is_empty() => lines.push(format!("Engines: {}", engines.join(", "))),
                    Some(_) => lines.push("Engines: none registered".into()),
                    None => lines.push("Engines: unknown".into()),
                }
                if deployments.is_empty() {
                    lines.push("Deployments: none".into());
                } else {
                    lines.push("Deployments:".into());
                    for d in deployments.iter().take(30) {
                        let ready = if d.is_ready() { ", serving" } else { "" };
                        lines.push(format!("- {}: {}{ready}", omakai_model::recipe::printable(&d.name), omakai_model::recipe::printable(&d.observed_state)));
                    }
                }
            }
        }
        lines.push(gpu_line);
        ToolOutput::ok(cap_text(&lines.join("\n"), OUTPUT_CAP_BYTES / 2))
    }
}
