//! Recipes from elsewhere: what a recipe repository offers, adding the ones named, and
//! removing one again.
//!
//! A source is untrusted. It is fetched into the cache, never into a directory recipes are
//! found in; only text is read from it, bounded in size and number; nothing in it is run;
//! and a link is never followed, in the listing or in a copy.

use crate::capyctl::{Capyctl, Missing, Program};
use crate::recipe::{Dirs, Hardware, MAX_TEXT_BYTES, Recipe, Weights, discover, printable, yaml_scalars};
use anyhow::{Context, Result, anyhow, bail};
use omakai_core::Config;
use omakai_proto::RecipeInfo;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The public recipe repository kept by the makers of Keystone: what `omakai model browse`
/// shows when no source is named. Its recipes are measured through Keystone (formerly
/// CapyCTL) on the hardware each one names; none is measured by Omakai. It moved from
/// `edurdias/capyctl-recipes` with the rename; GitHub sends the old address here, so a
/// source given by the old address still works.
pub const DEFAULT_SOURCE: &str = "https://github.com/shardiolabs/recipes";

/// A source with more recipes than this is not added whole unless `--all` says so: a
/// repository of recipes for every engine and card would fill the model list with
/// models the machine cannot run.
pub const WHOLE_SOURCE_LIMIT: usize = 5;

/// How many recipes of one source are read. A repository is not expected to come near it.
const MAX_RECIPES: usize = 2000;
/// How many directories are looked into while searching for them.
const MAX_DIRS: usize = 20_000;
/// What one recipe may hold when it is copied.
const MAX_COPY_FILES: usize = 200;
const MAX_COPY_BYTES: u64 = 64 * 1024 * 1024;
/// One git step (a clone, a fetch, a checkout). A recipe repository's text is small;
/// a step that takes longer is a network that is not answering.
const GIT_TIMEOUT: Duration = Duration::from_secs(180);
/// What is taken out of a repository to look at it: the files a recipe is read from.
const LISTED_FILES: [&str; 4] = ["deployment.yaml", "omakai.toml", "manifest.yaml", "README.md"];

/// Where recipes are to come from.
#[derive(Debug, Clone, PartialEq)]
pub enum Place {
    Dir(PathBuf),
    /// A single `deployment.yaml`.
    File(PathBuf),
    Git(String),
}

pub fn place(source: &str) -> Result<Place> {
    let source = source.trim();
    let local = match source.strip_prefix("~/") {
        Some(rest) => omakai_proto::paths::home_dir().join(rest),
        None => PathBuf::from(source),
    };
    if local.is_dir() {
        Ok(Place::Dir(local))
    } else if local.is_file() {
        Ok(Place::File(local))
    } else if is_git_url(source) {
        Ok(Place::Git(source.to_string()))
    } else {
        bail!("`{source}` is not a directory, a file or a git URL. Give the path of a recipe directory (with a deployment.yaml) or the URL of a recipe repository.")
    }
}

fn is_git_url(source: &str) -> bool {
    // A leading `-` would be read by git as an option, `::` names a helper program.
    !source.starts_with('-')
        && !source.contains("::")
        && !source.chars().any(char::is_whitespace)
        && (["http://", "https://", "ssh://", "git://", "file://", "git@"].iter().any(|p| source.starts_with(p)) || source.ends_with(".git"))
}

pub fn safe_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('.') && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// A source on disk, ready to be read.
#[derive(Debug)]
pub struct Checkout {
    pub root: PathBuf,
    /// The repository this is a cached copy of; `None` for a directory the user named.
    pub url: Option<String>,
    /// Said to the person when the copy could not be brought up to date.
    pub note: Option<String>,
}

/// Open `source` to look at it. A directory is read where it is. A git URL is fetched
/// into the cache: the first time a shallow clone holding only the files recipes are read
/// from, later a fetch of the newest commit. When that fetch fails and an earlier copy
/// is there, the earlier copy is shown and `note` says so.
pub async fn open(dirs: &Dirs, source: &str) -> Result<Checkout> {
    match place(source)? {
        Place::Dir(root) => Ok(Checkout { root, url: None, note: None }),
        Place::File(file) => bail!("{} is a single file, not a directory or a repository of recipes. Add it with: omakai model add {}", file.display(), file.display()),
        Place::Git(url) => fetch(dirs, &url).await,
    }
}

async fn fetch(dirs: &Dirs, url: &str) -> Result<Checkout> {
    let repo = url.trim_end_matches('/').trim_end_matches(".git").rsplit(['/', ':']).next().unwrap_or_default();
    if !safe_name(repo) {
        bail!("Cannot work out a directory name from `{url}`.");
    }
    let root = dirs.recipe_sources().join(format!("{repo}-{:016x}", fnv1a(url)));
    let at = root.to_string_lossy().to_string();
    if root.join(".git").is_dir() {
        let updated = async {
            git(&["-C", &at, "fetch", "--depth", "1", "--quiet", "origin", "HEAD"]).await?;
            git(&["-C", &at, "checkout", "--quiet", "--force", "--detach", "FETCH_HEAD"]).await
        };
        let note = match updated.await {
            Ok(()) => None,
            Err(e) if is_no_git(&e) => return Err(e),
            Err(e) => Some(format!("Could not update from {url}; showing the copy fetched earlier. {}", first_line(&e))),
        };
        return Ok(Checkout { root, url: Some(url.to_string()), note });
    }

    // Whatever is there is not a finished clone.
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(dirs.recipe_sources()).with_context(|| format!("cannot create {}", dirs.recipe_sources().display()))?;
    let cloned = async {
        // No file contents yet (`blob:none`), and no working tree: a recipe repository
        // can hold a gigabyte of benchmark reports, and looking at it needs a few
        // hundred small text files. A server without filtering sends everything instead.
        git(&["clone", "--depth", "1", "--filter=blob:none", "--no-checkout", "--quiet", "--", url, &at]).await?;
        let mut only = vec!["-C", &at, "sparse-checkout", "set", "--no-cone"];
        only.extend(LISTED_FILES);
        git(&only).await?;
        git(&["-C", &at, "checkout", "--quiet", "--force", "--detach", "HEAD"]).await
    };
    if let Err(e) = cloned.await {
        let _ = std::fs::remove_dir_all(&root);
        if is_no_git(&e) {
            return Err(e);
        }
        bail!("Could not fetch {url}. {e:#}\nCheck the address and the network, then run the command again.");
    }
    Ok(Checkout { root, url: Some(url.to_string()), note: None })
}

/// `git` is not installed.
#[derive(Debug)]
struct NoGit;

impl std::fmt::Display for NoGit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("git is needed to read a recipe repository, and it is not installed. Install it with: sudo pacman -S git")
    }
}

impl std::error::Error for NoGit {}

fn is_no_git(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.downcast_ref::<NoGit>().is_some())
}

fn first_line(error: &anyhow::Error) -> String {
    format!("{error:#}").lines().find(|l| !l.trim().is_empty()).unwrap_or_default().trim().to_string()
}

/// Run one git step. Nothing is asked on the terminal (a private repository fails
/// instead of waiting for a password), and large files kept outside git are not fetched.
async fn git(args: &[&str]) -> Result<()> {
    let run = tokio::process::Command::new("git")
        .args(args)
        .stdin(std::process::Stdio::null())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .kill_on_drop(true)
        .output();
    let out = match tokio::time::timeout(GIT_TIMEOUT, run).await {
        Err(_) => bail!("git did not finish within {} s and was stopped.", GIT_TIMEOUT.as_secs()),
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => return Err(anyhow::Error::new(NoGit)),
        Ok(Err(e)) => return Err(e).context("cannot run git"),
        Ok(Ok(out)) => out,
    };
    if !out.status.success() {
        let said = String::from_utf8_lossy(&out.stderr);
        let tail: Vec<&str> = said.trim().lines().rev().take(4).collect();
        bail!("git said: {}", tail.into_iter().rev().collect::<Vec<_>>().join(" "));
    }
    Ok(())
}

/// A stable name for a URL's cache directory. Not a secret and not a defence: two
/// URLs that collide would only share a cache that is fetched again.
fn fnv1a(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3))
}

/// One recipe a source offers.
#[derive(Debug, Clone)]
pub struct Offer {
    pub recipe: Recipe,
    /// Its directory relative to the source, with `/` between the parts (`.` for the source itself).
    pub path: String,
    /// What it is called in a listing and in `omakai model add`: the deployment name,
    /// or the path when two recipes of the source share that name.
    pub id: String,
}

#[derive(Debug, Default)]
pub struct Found {
    pub offers: Vec<Offer>,
    /// Directories that look like a recipe and are not listed, with the reason.
    pub skipped: Vec<(String, String)>,
    /// The source holds more than is read.
    pub truncated: bool,
}

/// Every recipe under `root`, by path. Like [`crate::recipe::recipe_dirs`], three levels
/// down at most, but for a source nobody vouches for: links are not followed, and what
/// is read is bounded.
pub fn scan(root: &Path, source: &str) -> Found {
    let mut found = Found::default();
    let mut dirs_seen = 0usize;
    walk(root, root, 3, source, &mut found, &mut dirs_seen);
    let names: Vec<String> = found.offers.iter().map(|o| o.recipe.name.clone()).collect();
    for offer in &mut found.offers {
        if names.iter().filter(|n| **n == offer.recipe.name).count() > 1 {
            offer.id = offer.path.clone();
        }
    }
    found
}

fn walk(root: &Path, dir: &Path, depth: u32, source: &str, found: &mut Found, dirs_seen: &mut usize) {
    *dirs_seen += 1;
    if found.offers.len() >= MAX_RECIPES || *dirs_seen > MAX_DIRS {
        found.truncated = true;
        return;
    }
    let path = relative(root, dir);
    if let Ok(meta) = std::fs::symlink_metadata(dir.join("deployment.yaml")) {
        match vet(dir, &meta).and_then(|()| Recipe::load(dir, source).map_err(|e| format!("{e:#}"))) {
            Ok(recipe) if !safe_name(&recipe.name) => {
                found.skipped.push((path, format!("its name `{}` cannot be used (letters, digits, `-`, `_` and `.` only)", printable(&recipe.name))));
            }
            Ok(recipe) => found.offers.push(Offer { id: recipe.name.clone(), recipe, path }),
            Err(why) => found.skipped.push((path, why)),
        }
        return;
    }
    if depth == 0 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut subs: Vec<PathBuf> = entries
        .flatten()
        // `file_type` does not follow a link, so a linked directory is not entered.
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()) && !e.file_name().to_string_lossy().starts_with('.'))
        .map(|e| e.path())
        .collect();
    subs.sort();
    for sub in subs {
        walk(root, &sub, depth - 1, source, found, dirs_seen);
    }
}

/// The files a recipe is read from must be plain files of a sane size.
fn vet(dir: &Path, deployment: &std::fs::Metadata) -> std::result::Result<(), String> {
    let check = |name: &str, meta: &std::fs::Metadata| {
        if meta.file_type().is_symlink() {
            Err(format!("{name} is a link"))
        } else if !meta.is_file() {
            Err(format!("{name} is not a file"))
        } else if meta.len() > MAX_TEXT_BYTES {
            Err(format!("{name} is larger than {} KiB", MAX_TEXT_BYTES / 1024))
        } else {
            Ok(())
        }
    };
    check("deployment.yaml", deployment)?;
    for name in ["omakai.toml", "manifest.yaml", "README.md"] {
        if let Ok(meta) = std::fs::symlink_metadata(dir.join(name)) {
            check(name, &meta)?;
        }
    }
    Ok(())
}

fn relative(root: &Path, dir: &Path) -> String {
    let parts: Vec<String> = dir.strip_prefix(root).unwrap_or(dir).components().map(|c| c.as_os_str().to_string_lossy().to_string()).collect();
    if parts.is_empty() { ".".into() } else { parts.join("/") }
}

/// What this machine has that decides whether a recipe can run on it.
#[derive(Debug, Clone, Default)]
pub struct Machine {
    pub hardware: Hardware,
    /// What Keystone lacks to run anything, if it is known to lack something.
    pub capyctl: Option<Missing>,
    /// Which program it is (Keystone or CapyCTL), for the commands a message names.
    pub program: Program,
    /// The engines registered with it; `None` when that cannot be told.
    pub engines: Option<Vec<String>>,
    /// The recipes already there, by name.
    pub have: Vec<String>,
}

impl Machine {
    /// Ask the machine. Never fails: what cannot be learned stays unknown, and unknown
    /// never rules a recipe out.
    pub async fn detect(config: &Config, dirs: &Dirs) -> Self {
        let capyctl = Capyctl::new(&config.capyctl);
        let missing = capyctl.missing().await;
        let engines = if missing.is_none() { capyctl.engines().await } else { None };
        Self {
            hardware: Hardware::detect().await,
            capyctl: missing,
            program: capyctl.program(),
            engines,
            have: discover(dirs, &config.model.recipe_dirs).into_iter().map(|r| r.name).collect(),
        }
    }

    /// What `recipe` waits for that is not the hardware: Keystone itself, or its engine.
    pub fn lacks(&self, recipe: &Recipe) -> Option<String> {
        if let Some(missing) = self.capyctl {
            return Some(missing.needs().to_string());
        }
        let engine = recipe.engine.as_deref()?;
        let registered = self.engines.as_ref()?;
        // A recipe with a manifest registers its own engine when it is first used.
        if recipe.manifest.is_some() || registered.iter().any(|e| e == engine) {
            return None;
        }
        Some(format!("needs the engine `{engine}`, which is not registered with {}", self.program.name()))
    }
}

/// One line of `omakai model browse`: a recipe on offer, as a row of the model list plus
/// what only an offer has.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Row {
    /// `name` is what `omakai model add` takes. `needs_setup` says what the machine
    /// lacks to run it, `downloaded` is true when it lacks nothing.
    #[serde(flatten)]
    pub info: RecipeInfo,
    pub engine: Option<String>,
    /// Where it is in the source.
    pub path: String,
    /// How its model is fetched: `command` (Omakai runs the recipe's download command,
    /// after asking), `capyctl` (CapyCTL downloads it), `by_hand` or `unknown`.
    pub weights: String,
    /// A recipe of this name is in the model list already: added before, or shipped.
    pub in_list: bool,
}

pub fn rows(found: &Found, machine: &Machine) -> Vec<Row> {
    found
        .offers
        .iter()
        .map(|offer| {
            let recipe = &offer.recipe;
            let lacks = machine.lacks(recipe);
            let info = RecipeInfo {
                name: offer.id.clone(),
                downloaded: lacks.is_none(),
                needs_setup: lacks,
                ..recipe.info(&machine.hardware, false)
            };
            Row { info, engine: recipe.engine.clone(), path: offer.path.clone(), weights: recipe.weights.id().into(), in_list: machine.have.contains(&recipe.name) }
        })
        .collect()
}

/// Keep the rows of one engine and those that mention `text` (in the name, the path, the
/// engine or the description), whatever the case.
pub fn filter(rows: Vec<Row>, engine: Option<&str>, text: Option<&str>) -> Vec<Row> {
    let text = text.map(str::to_lowercase);
    rows.into_iter()
        .filter(|row| engine.is_none_or(|e| row.engine.as_deref().is_some_and(|have| have.eq_ignore_ascii_case(e))))
        .filter(|row| {
            text.as_ref().is_none_or(|t| {
                [row.info.name.as_str(), row.path.as_str(), row.engine.as_deref().unwrap_or_default(), row.info.description.as_str()]
                    .iter()
                    .any(|field| field.to_lowercase().contains(t))
            })
        })
        .collect()
}

/// Add recipes from `source`: a recipe directory, a `deployment.yaml`, or a directory or
/// git repository holding several. With `names`, only those (by name, by path in the
/// source, or by directory name); with `all`, every one; with neither, every one when
/// there are at most [`WHOLE_SOURCE_LIMIT`]. A source added whole leaves alone the
/// recipes that are already there; one asked for by name must not be there yet. A local source goes to the user's recipes,
/// a git one to the community recipes. Nothing is written unless every recipe asked
/// for can be added, and nothing from the source is run. Returns the recipes as added.
pub async fn add(dirs: &Dirs, source: &str, names: &[String], all: bool) -> Result<Vec<Recipe>> {
    let source = source.trim();
    let checkout = match place(source)? {
        Place::File(file) => {
            if !names.is_empty() {
                bail!("{} is one recipe file, so there is nothing to name after it. Add it with: omakai model add {}", file.display(), file.display());
            }
            return add_file(dirs, &file).map(|added| vec![added]);
        }
        _ => open(dirs, source).await?,
    };
    let (kind, into) = if checkout.url.is_some() { ("community", dirs.community_recipes()) } else { ("user", dirs.user_recipes()) };
    let found = scan(&checkout.root, kind);
    if found.offers.is_empty() {
        let why = found.skipped.first().map(|(path, why)| format!(" ({path}: {why})")).unwrap_or_default();
        bail!("No recipe found in {source}{why}: a recipe is a directory with a Keystone (or CapyCTL) deployment.yaml, at most three directories down.");
    }

    let chosen: Vec<&Offer> = if !names.is_empty() {
        names.iter().map(|name| pick(&found, name, source)).collect::<Result<_>>()?
    } else if all || found.offers.len() <= WHOLE_SOURCE_LIMIT {
        found.offers.iter().collect()
    } else {
        bail!(
            "{source} holds {} recipes, too many to add at once. Look at them with: omakai model browse {source}\nThen add the ones you want with: omakai model add {source} <NAME>...\nOr add every one with: omakai model add {source} --all",
            found.offers.len()
        );
    };

    // Everything is checked before anything is written.
    let listed = discover(dirs, &[]);
    let mut plan: Vec<(&Offer, PathBuf)> = vec![];
    for offer in chosen {
        let name = &offer.recipe.name;
        if plan.iter().any(|(o, _)| o.recipe.name == *name) {
            if names.is_empty() {
                // Two recipes of one name in a source added whole: the first is kept, as in the model list.
                continue;
            }
            bail!("`{name}` was asked for twice, or two of the recipes named share that name. Name each one once, by its path in the source.");
        }
        // A recipe Omakai ships is measured, and may be the one recommended for the
        // machine. A repository's recipe of the same name would take its place in the
        // list unmeasured, so it is not let in by this door.
        let shipped = checkout.url.is_some() && listed.iter().any(|r| r.name == *name && r.source == "shipped");
        let there = [dirs.user_recipes(), dirs.community_recipes()].iter().map(|root| root.join(name)).find(|p| std::fs::symlink_metadata(p).is_ok());
        if (shipped || there.is_some()) && names.is_empty() && found.offers.len() > 1 {
            // A source added whole brings what is not there yet and leaves the rest as it is.
            continue;
        }
        if shipped {
            bail!(
                "A recipe named {name} ships with Omakai and is in the model list already. Use it with: omakai model use {name}\nTo have this one in its place all the same, copy its directory to {} yourself.",
                dirs.user_recipes().join(name).display()
            );
        }
        if let Some(there) = there {
            bail!(
                "A recipe named {name} is already there, in {}. To get this one in its place, remove that one with: omakai model remove {name}\nThen add it again.",
                there.display()
            );
        }
        plan.push((offer, into.join(name)));
    }

    if plan.is_empty() {
        bail!("Every recipe in {source} is already in the model list. To get one again, remove it with: omakai model remove <NAME>\nThen add it by name.");
    }
    if checkout.url.is_some() {
        take_out(&checkout.root, &plan).await?;
    }
    std::fs::create_dir_all(&into).with_context(|| format!("cannot create {}", into.display()))?;
    let mut added = vec![];
    for (offer, dest) in &plan {
        // Under a name recipes are never looked for in, until it is whole.
        let staging = into.join(format!(".adding-{}", offer.recipe.name));
        let _ = std::fs::remove_dir_all(&staging);
        // A cached repository holds a recipe's own files only; a directory the user
        // named is copied as it is.
        let copied = copy_recipe(&offer.recipe.dir, &staging, checkout.url.is_none())
            .and_then(|()| std::fs::rename(&staging, dest).with_context(|| format!("cannot write {}", dest.display())));
        if let Err(e) = copied {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(e.context(format!("{} was not added", offer.id)));
        }
        added.push(Recipe::load(dest, kind)?);
    }
    Ok(added)
}

/// [`add`] as the daemon offers it to clients from before recipes were added by name:
/// the whole source, when it is small. Returns the names added.
pub async fn add_recipes(dirs: &Dirs, source: &str) -> Result<Vec<String>> {
    Ok(add(dirs, source, &[], false).await?.into_iter().map(|r| r.name).collect())
}

fn add_file(dirs: &Dirs, file: &Path) -> Result<Recipe> {
    let text = crate::recipe::read_text(file).ok_or_else(|| anyhow!("cannot read {} (it must be a plain file of at most {} KiB)", file.display(), MAX_TEXT_BYTES / 1024))?;
    let name = yaml_scalars(&text).get("name").cloned().ok_or_else(|| anyhow!("{} has no `name:`; expected a Keystone (or CapyCTL) deployment.yaml.", file.display()))?;
    if !safe_name(&name) {
        bail!("The recipe name `{}` cannot be used as a directory name (letters, digits, `-`, `_` and `.` only).", printable(&name));
    }
    let dest = dirs.user_recipes().join(&name);
    if std::fs::symlink_metadata(&dest).is_ok() {
        bail!("A recipe named {name} is already there, in {}. To replace it, remove it with: omakai model remove {name}\nThen add it again.", dest.display());
    }
    std::fs::create_dir_all(&dest)
        .and_then(|_| std::fs::write(dest.join("deployment.yaml"), text))
        .with_context(|| format!("cannot write the recipe to {}", dest.display()))?;
    Recipe::load(&dest, "user")
}

/// The offer `wanted` names: by what the listing calls it, by its path in the source,
/// by its deployment name or by its directory name.
fn pick<'a>(found: &'a Found, wanted: &str, source: &str) -> Result<&'a Offer> {
    let wanted = wanted.trim().trim_end_matches('/');
    let exact: Vec<&Offer> = found.offers.iter().filter(|o| o.id == wanted || o.path == wanted).collect();
    let matches = if exact.is_empty() {
        found.offers.iter().filter(|o| o.recipe.name == wanted || o.path.rsplit('/').next() == Some(wanted)).collect()
    } else {
        exact
    };
    match matches.as_slice() {
        [one] => Ok(one),
        [] => {
            if let Some((path, why)) = found.skipped.iter().find(|(path, _)| path == wanted || path.rsplit('/').next() == Some(wanted)) {
                bail!("{path} in {source} cannot be added: {why}.");
            }
            let near = closest(found, wanted);
            let hint = if near.is_empty() { String::new() } else { format!(" The closest are: {}.", near.join(", ")) };
            bail!("There is no recipe named `{}` in {source}.{hint} See them all with: omakai model browse {source}", printable(wanted))
        }
        several => {
            let paths: Vec<&str> = several.iter().map(|o| o.path.as_str()).collect();
            bail!("`{wanted}` names more than one recipe in {source}. Say which by its path: {}.", paths.join(" or "))
        }
    }
}

/// Up to five names nearest to `wanted`: those holding it or held by it first, then by
/// how few letters differ.
fn closest(found: &Found, wanted: &str) -> Vec<String> {
    let wanted = wanted.to_lowercase();
    let mut scored: Vec<(usize, &str)> = found
        .offers
        .iter()
        .filter_map(|o| {
            let id = o.id.to_lowercase();
            let leaf = o.path.rsplit('/').next().unwrap_or_default().to_lowercase();
            if !wanted.is_empty() && (id.contains(&wanted) || leaf.contains(&wanted) || wanted.contains(&id)) {
                return Some((0, o.id.as_str()));
            }
            let distance = edits(&id, &wanted).min(edits(&leaf, &wanted));
            // More than a third of the letters wrong is another name, not a slip.
            (distance * 3 <= wanted.chars().count().max(id.chars().count())).then_some((distance, o.id.as_str()))
        })
        .collect();
    scored.sort();
    scored.into_iter().take(5).map(|(_, id)| id.to_string()).collect()
}

/// How many letters must be changed, added or dropped to turn `a` into `b`.
fn edits(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.iter().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let next = (diagonal + usize::from(x != y)).min(row[j] + 1).min(row[j + 1] + 1);
            diagonal = row[j + 1];
            row[j + 1] = next;
        }
    }
    row[b.len()]
}

/// Bring the files of the chosen recipes out of a cached repository: the files directly
/// in each recipe's directory (a download script, a manifest), not what lies under it
/// (benchmark reports, which is most of a repository's bulk).
async fn take_out(root: &Path, plan: &[(&Offer, PathBuf)]) -> Result<()> {
    let mut patterns = vec![];
    for (offer, _) in plan {
        if offer.path == "." {
            patterns.extend(["/*".to_string(), "!/*/".to_string()]);
            continue;
        }
        // The path becomes a pattern git reads; only plain names are let through.
        if !offer.path.split('/').all(safe_name) {
            bail!("{} was not added: its directory name cannot be used (letters, digits, `-`, `_` and `.` only).", offer.path);
        }
        patterns.extend([format!("/{}/*", offer.path), format!("!/{}/*/", offer.path)]);
    }
    let at = root.to_string_lossy().to_string();
    let mut args = vec!["-C", at.as_str(), "sparse-checkout", "add"];
    args.extend(patterns.iter().map(String::as_str));
    git(&args).await.context("could not fetch the files of the recipes named")
}

/// Copy a recipe directory. A link is refused, wherever it points: followed, it could
/// bring in any file the user can read. `deep` also copies what lies under the directory.
fn copy_recipe(from: &Path, to: &Path, deep: bool) -> Result<()> {
    fn copy(from: &Path, to: &Path, deep: bool, files: &mut usize, bytes: &mut u64) -> Result<()> {
        std::fs::create_dir_all(to).with_context(|| format!("cannot create {}", to.display()))?;
        for entry in std::fs::read_dir(from).with_context(|| format!("cannot read {}", from.display()))? {
            let entry = entry?;
            let (path, target) = (entry.path(), to.join(entry.file_name()));
            let meta = std::fs::symlink_metadata(&path).with_context(|| format!("cannot read {}", path.display()))?;
            if entry.file_name() == ".git" {
                continue;
            }
            if meta.file_type().is_symlink() {
                bail!("{} is a link, which could point at any file on this machine. A recipe is copied as plain files only.", path.display());
            }
            if meta.is_dir() {
                if deep {
                    copy(&path, &target, deep, files, bytes)?;
                }
                continue;
            }
            if !meta.is_file() {
                bail!("{} is neither a file nor a directory.", path.display());
            }
            *files += 1;
            *bytes += meta.len();
            if *files > MAX_COPY_FILES || *bytes > MAX_COPY_BYTES {
                bail!("it holds more than {MAX_COPY_FILES} files or {} MiB, which is not a recipe. Model files do not belong in one.", MAX_COPY_BYTES / (1024 * 1024));
            }
            std::fs::copy(&path, &target).with_context(|| format!("cannot copy {} to {}", path.display(), target.display()))?;
        }
        Ok(())
    }
    copy(from, to, deep, &mut 0, &mut 0)
}

/// What the person does next with a recipe that was just added: what is missing first,
/// then the command that starts it.
pub fn next_steps(recipe: &Recipe, machine: &Machine) -> Vec<String> {
    let name = &recipe.name;
    let mut steps = vec![];
    if let Some(reason) = recipe.unfit_reason(&machine.hardware) {
        // Nothing else matters for a model the machine cannot run.
        return vec![format!("It does not fit this machine: it {reason}."), format!("Remove it with: omakai model remove {name}")];
    }
    match (machine.capyctl, machine.lacks(recipe)) {
        (Some(missing), _) => steps.push(format!("It {}. {}", missing.needs(), missing.fix())),
        (None, Some(_)) => {
            let engine = recipe.engine.as_deref().unwrap_or_default();
            let (program, command) = (machine.program.name(), machine.program.command());
            steps.push(format!(
                "Its engine `{engine}` is not registered with {program}. Register it first: {command} engine add <path-to-the-engine> --name {engine}\nThe recipe's README says which engine and version."
            ));
        }
        (None, None) => {}
    }
    let readme = Some(recipe.dir.join("README.md")).filter(|p| p.is_file()).unwrap_or_else(|| recipe.deployment_file.clone());
    match &recipe.weights {
        Weights::Command if recipe.downloaded() => {}
        Weights::Command => steps.push(format!(
            "Its model is fetched by `{}`, a command that did not ship with Omakai: `omakai model use {name}` shows it and asks before running it.",
            recipe.download_command.as_deref().unwrap_or_default()
        )),
        Weights::Capyctl => steps.push(format!("{} downloads its model the first time it starts, which can take a long while.", machine.program.name())),
        Weights::ByHand(_) | Weights::Unknown => {
            steps.push(format!("This recipe does not say how to fetch its model, and Omakai cannot fetch it for you. See {}", readme.display()));
        }
    }
    steps.push(format!("Use it with: omakai model use {name}"));
    steps
}

/// Remove a recipe the user added (theirs or a community one). Never one that ships with
/// Omakai, never the one in use (`in_use`, as the daemon or the recorded choice names
/// it), and never anything outside the two directories Omakai adds recipes to.
/// Returns the directory removed.
pub fn remove(dirs: &Dirs, config: &Config, name: &str, in_use: Option<&str>) -> Result<PathBuf> {
    let name = name.strip_prefix("capyctl:").unwrap_or(name);
    let Some(recipe) = discover(dirs, &config.model.recipe_dirs).into_iter().find(|r| r.name == name) else {
        bail!(
            "There is no recipe named `{}`. `omakai model list --all` shows the models; an endpoint is removed with: omakai model endpoint remove <name>",
            printable(name)
        );
    };
    if recipe.source == "shipped" {
        bail!("{name} ships with Omakai and cannot be removed. It takes no space until its model is downloaded.");
    }
    let inside = |root: PathBuf| recipe.dir.strip_prefix(&root).is_ok_and(|rest| !rest.as_os_str().is_empty());
    if !inside(dirs.user_recipes()) && !inside(dirs.community_recipes()) {
        bail!(
            "{name} is in {}, a directory Omakai does not manage ([model] recipe_dirs in config.toml, or the recipes directory itself). Remove it there.",
            recipe.dir.display()
        );
    }
    if in_use.is_some_and(|used| used == name || used.strip_prefix("capyctl:") == Some(name)) {
        bail!("{name} is the model in use. Switch to another one first with: omakai model use <name>\nOr stop it with: omakai model stop");
    }
    std::fs::remove_dir_all(&recipe.dir).with_context(|| format!("cannot remove {}", recipe.dir.display()))?;
    Ok(recipe.dir)
}
