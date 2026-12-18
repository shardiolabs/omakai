//! Recipes from elsewhere: listing what a source offers, adding by name, removing.
//! The "remote" is a directory, or a git repository made here; nothing needs the network.

mod common;

use common::{Stub, install_recipe};
use omakai_core::Config;
use omakai_model::browse::{self, Machine, Place, WHOLE_SOURCE_LIMIT};
use omakai_model::capyctl::{Capyctl, Missing, parse_engines};
use omakai_model::recipe::{Dirs, Hardware, Recipe, Weights, discover};
use std::path::{Path, PathBuf};

fn dirs(root: &Path) -> Dirs {
    Dirs { config: root.join("config"), data: root.join("data"), share: root.join("share"), cache: root.join("cache") }
}

fn recipe(root: &Path, path: &str, deployment: &str) -> PathBuf {
    let dir = root.join(path);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("deployment.yaml"), deployment).unwrap();
    dir
}

/// A source laid out like a public recipe repository: one directory per engine, recipes
/// that were not written for Omakai (no index), and one that was.
fn source(root: &Path) -> PathBuf {
    let up = root.join("upstream/capy-recipes");
    let gemma = recipe(
        &up,
        "llamacpp/gemma-4-26b-a4b-qat-8gib",
        "# Gemma 4 on llama.cpp\nname: gemma4-26b-8gib\nengine: llamacpp\nmodel:\n  source:\n    type: huggingface\n    repo: google/gemma-4-26B\nresources: {gpu: 6.5GiB, ram: 16GiB}\nengine_config:\n  context_length: 32768\n",
    );
    std::fs::write(gemma.join("README.md"), "# Gemma 4 26B-A4B QAT on llama.cpp, 8 GiB\n\nMeasured through CapyCTL.\n").unwrap();
    std::fs::create_dir_all(gemma.join("bench")).unwrap();
    std::fs::write(gemma.join("bench/report.html"), "<html>a large report</html>").unwrap();
    recipe(&up, "llamacpp/qwen-24gib", "name: qwen-24gib\nengine: llamacpp\nmodel: Qwen-GGUF\nresources: {gpu: 22GiB, ram: 8GiB}\n");
    recipe(&up, "llamacpp/clef", "name: clef\nengine: llamacpp\nmodel: Clef-GGUF\napi: decisions\n");
    recipe(&up, "vllm/gemma-fp8", "# Gemma 4 FP8 on vLLM\nname: gemma-fp8\nengine: vllm\nmodel: {hf: RedHatAI/gemma@24225d6}\nengine_config:\n  context_length: 65536\n");
    recipe(&up, "sglang/frognano", "name: frognano\nengine: sglang\nmodel: {hf: org/frognano@abc}\n");
    let scripted = recipe(&up, "llamacpp/scripted", "name: scripted\nengine: llamacpp\nmodel: Scripted-GGUF\n");
    std::fs::write(scripted.join("omakai.toml"), "description = \"Fetched by a script.\"\n[download]\ncommand = \"bash download.sh\"\ncheck_path = \"model.gguf\"\n").unwrap();
    std::fs::write(scripted.join("download.sh"), "touch ran-at-add-time\ntouch model.gguf\n").unwrap();
    std::fs::write(up.join("README.md"), "# Recipes\n").unwrap();
    up
}

/// An 8 GB card, CapyCTL running, llama.cpp registered.
fn small_machine() -> Machine {
    Machine { hardware: Hardware { gpu_mib: Some(8192), ram_mib: Some(32768) }, capyctl: None, program: Default::default(), engines: Some(vec!["llamacpp".into()]), have: vec![] }
}

fn git(dir: &Path, args: &[&str]) -> bool {
    std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "init.defaultBranch=main", "-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Commit everything in `repo`. False (after saying so) when git cannot be used here.
fn commit(repo: &Path) -> bool {
    let ok = (repo.join(".git").exists() || git(repo, &["init", "-q"])) && git(repo, &["add", "-A"]) && git(repo, &["commit", "-q", "-m", "recipes"]);
    if !ok {
        eprintln!("git is not usable here; skipping");
    }
    ok
}

fn names(recipes: &[Recipe]) -> Vec<&str> {
    recipes.iter().map(|r| r.name.as_str()).collect()
}

#[test]
fn a_directory_is_listed_with_what_each_recipe_needs() {
    let tmp = tempfile::tempdir().unwrap();
    let up = source(tmp.path());
    let found = browse::scan(&up, "community");
    assert!(found.skipped.is_empty() && !found.truncated, "{:?}", found.skipped);
    let rows = browse::rows(&found, &small_machine());
    let row = |name: &str| rows.iter().find(|r| r.info.name == name).unwrap_or_else(|| panic!("no {name}"));
    assert_eq!(rows.len(), 6);

    // Fits, its engine is there, and CapyCTL fetches the model: nothing is lacking.
    let gemma = row("gemma4-26b-8gib");
    assert_eq!((gemma.engine.as_deref(), gemma.path.as_str(), gemma.weights.as_str()), (Some("llamacpp"), "llamacpp/gemma-4-26b-a4b-qat-8gib", "capyctl"));
    assert_eq!((gemma.info.context_tokens, gemma.info.gpu_mib, gemma.info.ram_mib), (Some(32768), Some(6656), Some(16384)));
    assert_eq!((gemma.info.unfit_reason.as_deref(), gemma.info.needs_setup.as_deref(), gemma.info.downloaded), (None, None, true));
    // The README's title describes a recipe that has no index of its own.
    assert_eq!(gemma.info.description, "Gemma 4 26B-A4B QAT on llama.cpp, 8 GiB. Keystone downloads the model the first time it starts.");
    assert_eq!((gemma.info.source.as_str(), gemma.info.provider.as_str(), gemma.info.tool_call_score.as_deref()), ("community", "capyctl", None));

    // Too large for the card.
    let qwen = row("qwen-24gib");
    assert_eq!(qwen.info.unfit_reason.as_deref(), Some("needs 22528 MiB of GPU memory, this machine has 8192 MiB"));
    // Not a chat model, whatever the hardware.
    assert_eq!(row("clef").info.unfit_reason.as_deref(), Some("answers `decisions` requests, not chat"));

    // An engine CapyCTL does not have. The comment that opens the deployment describes it.
    let fp8 = row("gemma-fp8");
    assert_eq!(fp8.info.needs_setup.as_deref(), Some("needs the engine `vllm`, which is not registered with Keystone"));
    assert!(!fp8.info.downloaded && fp8.info.unfit_reason.is_none());
    assert!(fp8.info.description.starts_with("Gemma 4 FP8 on vLLM."), "{}", fp8.info.description);

    // Nothing says how the model gets there, and the listing says so.
    let frog_free = recipe(&up, "llamacpp/by-hand", "name: by-hand\nengine: llamacpp\nmodel: Some-GGUF\n");
    let by_hand = Recipe::load(&frog_free, "community").unwrap();
    assert_eq!(by_hand.weights, Weights::ByHand("Some-GGUF".into()));
    assert_eq!(by_hand.about(), "This recipe does not say how to fetch its model (`Some-GGUF` in Keystone's model store, ~/models); see its README or deployment.yaml.");

    // A recipe written for Omakai brings its own command; it is described, not run.
    let scripted = row("scripted");
    assert_eq!((scripted.weights.as_str(), scripted.info.description.as_str()), ("command", "Fetched by a script."));
    assert!(!up.join("llamacpp/scripted/ran-at-add-time").exists());
}

#[test]
fn without_capyctl_every_recipe_waits_for_it_and_unknown_engines_rule_nothing_out() {
    let tmp = tempfile::tempdir().unwrap();
    let found = browse::scan(&source(tmp.path()), "community");

    let none = Machine { capyctl: Some(Missing::Program), ..Machine::default() };
    for row in browse::rows(&found, &none) {
        assert_eq!(row.info.needs_setup.as_deref(), Some("needs Keystone (formerly CapyCTL), which is not installed"), "{}", row.info.name);
    }
    // CapyCTL is there and cannot say which engines it has: nothing is claimed missing,
    // and with unknown hardware only the decision model is ruled out.
    let unknown = Machine::default();
    let rows = browse::rows(&found, &unknown);
    assert!(rows.iter().all(|r| r.info.needs_setup.is_none()));
    assert_eq!(rows.iter().filter(|r| r.info.unfit_reason.is_some()).map(|r| r.info.name.as_str()).collect::<Vec<_>>(), ["clef"]);
}

#[test]
fn filters_narrow_by_engine_and_by_text() {
    let tmp = tempfile::tempdir().unwrap();
    let found = browse::scan(&source(tmp.path()), "community");
    let rows = || browse::rows(&found, &small_machine());
    let got = |engine: Option<&str>, text: Option<&str>| browse::filter(rows(), engine, text).into_iter().map(|r| r.info.name).collect::<Vec<_>>();

    assert_eq!(got(Some("vllm"), None), ["gemma-fp8"]);
    assert_eq!(got(Some("LLAMACPP"), None).len(), 4);
    // The name, the path, the engine and the description are all looked in.
    assert_eq!(got(None, Some("GEMMA")), ["gemma4-26b-8gib", "gemma-fp8"]);
    assert_eq!(got(None, Some("qat")), ["gemma4-26b-8gib"], "from its directory and its README");
    assert_eq!(got(Some("llamacpp"), Some("gemma")), ["gemma4-26b-8gib"]);
    assert!(got(None, Some("no such model")).is_empty());
}

#[test]
fn the_listing_is_json_a_program_can_read() {
    let tmp = tempfile::tempdir().unwrap();
    let found = browse::scan(&source(tmp.path()), "community");
    let have = Machine { have: vec!["gemma4-26b-8gib".into()], ..small_machine() };
    let rows = browse::rows(&found, &have);
    let v = serde_json::to_value(rows.iter().find(|r| r.info.name == "gemma4-26b-8gib").unwrap()).unwrap();
    // A row of the model list, with what only an offer has beside it.
    assert_eq!(v["name"], "gemma4-26b-8gib");
    assert_eq!((&v["engine"], &v["path"], &v["weights"], &v["in_list"]), (&"llamacpp".into(), &"llamacpp/gemma-4-26b-a4b-qat-8gib".into(), &"capyctl".into(), &true.into()));
    assert_eq!((&v["context_tokens"], &v["gpu_mib"], &v["source"]), (&32768.into(), &6656.into(), &"community".into()));
    assert!(v.get("needs_setup").is_none() && v["unfit_reason"].is_null());
}

#[test]
fn what_cannot_be_trusted_is_skipped_and_named() {
    let tmp = tempfile::tempdir().unwrap();
    let up = tmp.path().join("up");
    recipe(&up, "good", "name: good\n");
    recipe(&up, "escapes", "name: ../../evil\n");
    recipe(&up, "nameless", "kind: deployment\n");
    let huge = recipe(&up, "huge", "name: huge\n");
    std::fs::write(huge.join("README.md"), vec![b'x'; 300 * 1024]).unwrap();
    // A deployment that is a link to a file elsewhere, and a whole recipe behind a link.
    let secret = tmp.path().join("secret.yaml");
    std::fs::write(&secret, "name: secret\n").unwrap();
    std::fs::create_dir_all(up.join("linked-file")).unwrap();
    std::os::unix::fs::symlink(&secret, up.join("linked-file/deployment.yaml")).unwrap();
    let outside = recipe(tmp.path(), "outside", "name: outside\n");
    std::os::unix::fs::symlink(&outside, up.join("linked-dir")).unwrap();
    // Text that would move the cursor or recolour the terminal is not passed on.
    recipe(&up, "loud", "# \x1b[31mred\x1b[0m and a\ttab\nname: loud\nengine: \"ll\x07ama\"\n");

    let found = browse::scan(&up, "community");
    assert_eq!(found.offers.iter().map(|o| o.id.as_str()).collect::<Vec<_>>(), ["good", "loud"], "{:?}", found.skipped);
    let why = |path: &str| found.skipped.iter().find(|(p, _)| p == path).map(|(_, why)| why.as_str()).unwrap_or_else(|| panic!("{path} was not skipped"));
    assert!(why("escapes").contains("cannot be used"), "{}", why("escapes"));
    assert!(why("nameless").contains("no `name:`"), "{}", why("nameless"));
    assert_eq!(why("huge"), "README.md is larger than 256 KiB");
    assert_eq!(why("linked-file"), "deployment.yaml is a link");
    assert!(!found.skipped.iter().any(|(p, _)| p == "linked-dir"), "a linked directory is not entered at all");

    let loud = &found.offers[1].recipe;
    assert_eq!((loud.description.as_str(), loud.engine.as_deref()), ("[31mred[0m and a tab", Some("llama")));
}

#[test]
fn two_recipes_of_one_name_are_told_apart_by_their_path() {
    let tmp = tempfile::tempdir().unwrap();
    let up = tmp.path().join("up");
    recipe(&up, "vllm/frognano", "name: frognano\nengine: vllm\n");
    recipe(&up, "sglang/frognano", "name: frognano\nengine: sglang\n");
    recipe(&up, "sglang/other", "name: other\n");
    let found = browse::scan(&up, "community");
    assert_eq!(found.offers.iter().map(|o| o.id.as_str()).collect::<Vec<_>>(), ["sglang/frognano", "other", "vllm/frognano"]);
}

#[tokio::test]
async fn a_git_repository_is_fetched_into_the_cache_and_updated() {
    let tmp = tempfile::tempdir().unwrap();
    let (d, up) = (dirs(tmp.path()), source(tmp.path()));
    if !commit(&up) {
        return;
    }
    let url = format!("file://{}", up.display());
    assert_eq!(browse::place(&url).unwrap(), Place::Git(url.clone()));

    let checkout = browse::open(&d, &url).await.unwrap();
    assert!(checkout.root.starts_with(d.recipe_sources()) && checkout.note.is_none());
    assert_eq!(browse::scan(&checkout.root, "community").offers.len(), 6);
    // Looking takes the text recipes are read from, not what else a repository holds.
    assert!(checkout.root.join("llamacpp/gemma-4-26b-a4b-qat-8gib/README.md").is_file());
    assert!(!checkout.root.join("llamacpp/gemma-4-26b-a4b-qat-8gib/bench").exists());
    assert!(!checkout.root.join("llamacpp/scripted/download.sh").exists());
    // Nothing reached a directory recipes are found in.
    assert!(discover(&d, &[]).is_empty() && !d.community_recipes().exists() && !d.user_recipes().exists());

    // A later look brings what changed.
    recipe(&up, "llamacpp/newer", "name: newer\nengine: llamacpp\n");
    assert!(commit(&up));
    let again = browse::open(&d, &url).await.unwrap();
    assert_eq!(again.root, checkout.root);
    assert!(browse::scan(&again.root, "community").offers.iter().any(|o| o.id == "newer"));

    // The repository went away (or the network did): the earlier copy is shown, and said to be one.
    std::fs::rename(&up, tmp.path().join("moved")).unwrap();
    let stale = browse::open(&d, &url).await.unwrap();
    assert!(stale.note.as_deref().is_some_and(|n| n.contains("Could not update") && n.contains("copy fetched earlier")), "{:?}", stale.note);
    assert_eq!(browse::scan(&stale.root, "community").offers.len(), 7);

    // With nothing fetched before, it is an error that says what to do.
    let err = format!("{:#}", browse::open(&d, &format!("file://{}/missing.git", tmp.path().display())).await.unwrap_err());
    assert!(err.contains("Could not fetch") && err.contains("Check the address and the network"), "{err}");
    assert_eq!(std::fs::read_dir(d.recipe_sources()).unwrap().count(), 1, "a failed clone leaves nothing behind");
}

#[tokio::test]
async fn a_source_that_is_no_place_is_refused_before_git_sees_it() {
    let tmp = tempfile::tempdir().unwrap();
    let d = dirs(tmp.path());
    for bad in ["gemma", "--upload-pack=touch pwned.git", "ext::sh -c touch% pwned.git", "https://example.com/a b.git"] {
        let err = format!("{:#}", browse::open(&d, bad).await.unwrap_err());
        assert!(err.contains("is not a directory, a file or a git URL"), "{bad}: {err}");
    }
    assert!(!d.cache.exists());
}

#[tokio::test]
async fn recipes_are_added_by_name_from_a_repository() {
    let tmp = tempfile::tempdir().unwrap();
    let (d, up) = (dirs(tmp.path()), source(tmp.path()));
    if !commit(&up) {
        return;
    }
    let url = format!("file://{}", up.display());

    // More than a handful: not added whole, and the way to choose is named.
    assert!(browse::scan(&up, "community").offers.len() > WHOLE_SOURCE_LIMIT);
    let err = format!("{:#}", browse::add(&d, &url, &[], false).await.unwrap_err());
    assert!(err.contains("holds 6 recipes") && err.contains(&format!("omakai model browse {url}")), "{err}");
    assert!(err.contains(&format!("omakai model add {url} <NAME>...")) && err.contains(&format!("omakai model add {url} --all")), "{err}");
    assert!(discover(&d, &[]).is_empty());

    // By the name the listing shows, and by the directory the repository keeps it in.
    let added = browse::add(&d, &url, &["scripted".into(), "gemma-4-26b-a4b-qat-8gib".into()], false).await.unwrap();
    assert_eq!(names(&added), ["scripted", "gemma4-26b-8gib"]);
    assert!(added.iter().all(|r| r.source == "community" && r.dir.starts_with(d.community_recipes())));
    let listed = discover(&d, &[]);
    assert_eq!(names(&listed), ["gemma4-26b-8gib", "scripted"], "only what was named, not the repository");
    // The recipe's own files, under its name; the script is there to be read, and was not run.
    let gemma = d.community_recipes().join("gemma4-26b-8gib");
    assert!(gemma.join("deployment.yaml").is_file() && gemma.join("README.md").is_file());
    assert!(!gemma.join("bench").exists() && !gemma.join(".git").exists());
    let scripted = d.community_recipes().join("scripted");
    assert!(scripted.join("download.sh").is_file() && scripted.join("omakai.toml").is_file());
    assert!(!scripted.join("ran-at-add-time").exists() && !scripted.join("model.gguf").exists());

    // Already there: said, with the way to replace it.
    let err = format!("{:#}", browse::add(&d, &url, &["scripted".into()], false).await.unwrap_err());
    assert!(err.contains("A recipe named scripted is already there") && err.contains("omakai model remove scripted"), "{err}");

    // A name that is not there lists the closest ones.
    let err = format!("{:#}", browse::add(&d, &url, &["gemma".into()], false).await.unwrap_err());
    assert!(err.contains("There is no recipe named `gemma`") && err.contains("The closest are: gemma-fp8, gemma4-26b-8gib."), "{err}");
    let err = format!("{:#}", browse::add(&d, &url, &["frognono".into()], false).await.unwrap_err());
    assert!(err.contains("The closest are: frognano."), "{err}");
    let err = format!("{:#}", browse::add(&d, &url, &["zzz".into()], false).await.unwrap_err());
    assert!(!err.contains("closest") && err.contains(&format!("omakai model browse {url}")), "{err}");
    // One missing name adds none of the others.
    assert!(browse::add(&d, &url, &["frognano".into(), "nope".into()], false).await.is_err());
    assert_eq!(discover(&d, &[]).len(), 2);

    // `--all` adds every one that is not there yet.
    let added = browse::add(&d, &url, &[], true).await.unwrap();
    assert_eq!(names(&added), ["clef", "qwen-24gib", "frognano", "gemma-fp8"]);
    assert_eq!(discover(&d, &[]).len(), 6);
    let err = format!("{:#}", browse::add(&d, &url, &[], true).await.unwrap_err());
    assert!(err.contains("Every recipe in") && err.contains("already in the model list"), "{err}");
}

/// A repository may hold a recipe under the name of one Omakai ships. The shipped one is
/// measured and may be the one recommended; a copy from elsewhere does not take its place.
#[tokio::test]
async fn a_repository_does_not_replace_a_recipe_omakai_ships() {
    let tmp = tempfile::tempdir().unwrap();
    let d = dirs(tmp.path());
    let up = tmp.path().join("up");
    recipe(&up, "llamacpp/tiny", "name: tiny-indexed\nengine: llamacpp\n");
    recipe(&up, "llamacpp/other", "name: other\nengine: llamacpp\n");
    if !commit(&up) {
        return;
    }
    install_recipe("recipe-indexed", &d.share.join("recipes"));
    let url = format!("file://{}", up.display());

    let err = format!("{:#}", browse::add(&d, &url, &["tiny-indexed".into()], false).await.unwrap_err());
    assert!(err.contains("ships with Omakai") && err.contains("omakai model use tiny-indexed"), "{err}");
    // Added whole, the repository brings the rest.
    assert_eq!(names(&browse::add(&d, &url, &[], false).await.unwrap()), ["other"]);
    let listed = discover(&d, &[]);
    assert_eq!(listed.iter().map(|r| (r.name.as_str(), r.source.as_str())).collect::<Vec<_>>(), [("other", "community"), ("tiny-indexed", "shipped")]);

    // What came from elsewhere is never the model Omakai suggests or starts by itself.
    let rows: Vec<_> = listed.iter().filter(|r| r.source != "shipped").map(|r| r.info(&Hardware::default(), false)).collect();
    assert_eq!(omakai_model::recommended(&rows), None);
    assert_eq!(omakai_model::built_in_default(&rows), None);
}

#[tokio::test]
async fn a_directory_of_recipes_is_added_the_same_way_and_one_recipe_as_before() {
    let tmp = tempfile::tempdir().unwrap();
    let (d, up) = (dirs(tmp.path()), source(tmp.path()));
    let at = up.to_string_lossy().to_string();

    let err = format!("{:#}", browse::add(&d, &at, &[], false).await.unwrap_err());
    assert!(err.contains("holds 6 recipes"), "{err}");
    let added = browse::add(&d, &at, &["vllm/gemma-fp8".into()], false).await.unwrap();
    assert_eq!((names(&added), added[0].source.as_str()), (vec!["gemma-fp8"], "user"));
    assert!(d.user_recipes().join("gemma-fp8/deployment.yaml").is_file());

    // One recipe directory: no name needed, everything in it comes along.
    let single = up.join("llamacpp/gemma-4-26b-a4b-qat-8gib").to_string_lossy().to_string();
    assert_eq!(names(&browse::add(&d, &single, &[], false).await.unwrap()), ["gemma4-26b-8gib"]);
    assert!(d.user_recipes().join("gemma4-26b-8gib/bench/report.html").is_file());
    let err = format!("{:#}", browse::add(&d, &single, &[], false).await.unwrap_err());
    assert!(err.contains("already there") && err.contains("omakai model remove gemma4-26b-8gib"), "{err}");

    // A few recipes are a source small enough to add whole.
    let few = install_recipe("recipe-indexed", &tmp.path().join("few"));
    install_recipe("recipe-fast", &tmp.path().join("few"));
    let whole = few.parent().unwrap().to_string_lossy().to_string();
    assert_eq!(names(&browse::add(&d, &whole, &[], false).await.unwrap()), ["inkling-2-mini-fast", "tiny-indexed"]);

    // A single deployment.yaml.
    let file = tmp.path().join("solo.yaml");
    std::fs::write(&file, "name: solo\nengine: llamacpp\n").unwrap();
    assert_eq!(omakai_model::add_recipes(&d, &file.to_string_lossy()).await.unwrap(), ["solo"]);
    assert!(d.user_recipes().join("solo/deployment.yaml").is_file());
    let err = format!("{:#}", browse::add(&d, &file.to_string_lossy(), &["solo".into()], false).await.unwrap_err());
    assert!(err.contains("is one recipe file"), "{err}");
    // Names cannot escape the recipes directory.
    std::fs::write(&file, "name: ../evil\n").unwrap();
    let err = format!("{:#}", browse::add(&d, &file.to_string_lossy(), &[], false).await.unwrap_err());
    assert!(err.contains("cannot be used as a directory name"), "{err}");
    assert!(!d.config.join("evil").exists());

    let err = format!("{:#}", browse::add(&d, "definitely not a thing", &[], false).await.unwrap_err());
    assert!(err.contains("not a directory, a file or a git URL"), "{err}");
    let empty = tmp.path().join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    assert!(format!("{:#}", browse::add(&d, &empty.to_string_lossy(), &[], false).await.unwrap_err()).contains("No recipe found"));
}

#[tokio::test]
async fn links_and_bad_names_are_never_written() {
    let tmp = tempfile::tempdir().unwrap();
    let d = dirs(tmp.path());
    let up = tmp.path().join("up");
    let secret = tmp.path().join("secret");
    std::fs::write(&secret, "the user's private file").unwrap();

    // A recipe that carries a link to a file elsewhere: copying it would bring that file in.
    let linked = recipe(&up, "linked", "name: linked\n");
    std::os::unix::fs::symlink(&secret, linked.join("notes.txt")).unwrap();
    let err = format!("{:#}", browse::add(&d, &up.to_string_lossy(), &["linked".into()], false).await.unwrap_err());
    assert!(err.contains("linked was not added") && err.contains("is a link"), "{err}");
    assert!(!d.user_recipes().join("linked").exists(), "nothing half-written is left");
    assert!(discover(&d, &[]).is_empty());

    // A name that would leave the recipes directory is refused by path, with the reason.
    recipe(&up, "escapes", "name: ../../evil\n");
    let err = format!("{:#}", browse::add(&d, &up.to_string_lossy(), &["escapes".into()], false).await.unwrap_err());
    assert!(err.contains("escapes") && err.contains("cannot be added") && err.contains("cannot be used"), "{err}");
    // Added whole, such a source brings only what is sound, and fails on the link.
    std::fs::remove_file(linked.join("notes.txt")).unwrap();
    assert_eq!(names(&browse::add(&d, &up.to_string_lossy(), &[], false).await.unwrap()), ["linked"]);
    assert!(!tmp.path().join("evil").exists() && !d.config.join("evil").exists());

    // Model files do not belong in a recipe: one that large is not copied.
    let fat = recipe(&up, "fat", "name: fat\n");
    let weights = std::fs::File::create(fat.join("model.gguf")).unwrap();
    weights.set_len(65 * 1024 * 1024).unwrap();
    let err = format!("{:#}", browse::add(&d, &up.to_string_lossy(), &["fat".into()], false).await.unwrap_err());
    assert!(err.contains("fat was not added") && err.contains("which is not a recipe"), "{err}");
    assert!(!d.user_recipes().join("fat").exists());
}

#[tokio::test]
async fn a_recipe_one_added_can_be_removed_and_others_cannot() {
    let tmp = tempfile::tempdir().unwrap();
    let (d, up) = (dirs(tmp.path()), source(tmp.path()));
    let config = Config::default();
    browse::add(&d, &up.to_string_lossy(), &["scripted".into(), "frognano".into()], false).await.unwrap();
    install_recipe("recipe-indexed", &d.share.join("recipes"));

    // The one in use stays, however it is named.
    for used in ["scripted", "capyctl:scripted"] {
        let err = format!("{:#}", browse::remove(&d, &config, "scripted", Some(used)).unwrap_err());
        assert!(err.contains("scripted is the model in use") && err.contains("omakai model use <name>"), "{err}");
    }
    assert!(d.user_recipes().join("scripted").is_dir());

    let removed = browse::remove(&d, &config, "capyctl:scripted", Some("frognano")).unwrap();
    assert_eq!(removed, d.user_recipes().join("scripted"));
    assert!(!removed.exists());
    assert_eq!(names(&discover(&d, &[])), ["frognano", "tiny-indexed"]);

    // One that ships with Omakai is not the user's to remove.
    let err = format!("{:#}", browse::remove(&d, &config, "tiny-indexed", None).unwrap_err());
    assert!(err.contains("ships with Omakai and cannot be removed"), "{err}");
    assert!(d.share.join("recipes/recipe-indexed/deployment.yaml").is_file());

    // Nor one in a directory the user pointed Omakai at, or the recipes directory itself.
    let mut pointed = Config::default();
    let extra = recipe(tmp.path(), "mine/own", "name: own\n");
    pointed.model.recipe_dirs = vec![extra.parent().unwrap().to_path_buf()];
    let err = format!("{:#}", browse::remove(&d, &pointed, "own", None).unwrap_err());
    assert!(err.contains("a directory Omakai does not manage"), "{err}");
    assert!(extra.is_dir());
    std::fs::write(d.user_recipes().join("deployment.yaml"), "name: top\n").unwrap();
    assert!(browse::remove(&d, &config, "top", None).is_err());
    assert!(d.user_recipes().join("frognano").is_dir(), "the recipes directory was not removed with it");
    std::fs::remove_file(d.user_recipes().join("deployment.yaml")).unwrap();

    let err = format!("{:#}", browse::remove(&d, &config, "nope", None).unwrap_err());
    assert!(err.contains("There is no recipe named `nope`") && err.contains("omakai model endpoint remove"), "{err}");
}

#[test]
fn what_to_do_next_names_what_is_missing_first() {
    let tmp = tempfile::tempdir().unwrap();
    let up = source(tmp.path());
    let load = |path: &str| Recipe::load(&up.join(path), "community").unwrap();
    let machine = small_machine();

    assert_eq!(
        browse::next_steps(&load("llamacpp/gemma-4-26b-a4b-qat-8gib"), &machine),
        ["Keystone downloads its model the first time it starts, which can take a long while.", "Use it with: omakai model use gemma4-26b-8gib"]
    );
    let steps = browse::next_steps(&load("vllm/gemma-fp8"), &machine);
    assert!(steps[0].starts_with("Its engine `vllm` is not registered with Keystone. Register it first: keystone engine add <path-to-the-engine> --name vllm"), "{steps:?}");
    // A machine that has CapyCTL is told the commands of CapyCTL.
    let capyctl = Machine { program: omakai_model::capyctl::Program::Capyctl, ..small_machine() };
    let steps = browse::next_steps(&load("vllm/gemma-fp8"), &capyctl);
    assert!(steps[0].starts_with("Its engine `vllm` is not registered with CapyCTL. Register it first: capyctl engine add <path-to-the-engine> --name vllm"), "{steps:?}");
    assert_eq!(steps.last().unwrap(), "Use it with: omakai model use gemma-fp8");

    let steps = browse::next_steps(&load("llamacpp/scripted"), &machine);
    assert!(steps[0].contains("`bash download.sh`") && steps[0].contains("shows it and asks before running it"), "{steps:?}");

    let steps = browse::next_steps(&load("llamacpp/qwen-24gib"), &machine);
    assert_eq!(steps, ["It does not fit this machine: it needs 22528 MiB of GPU memory, this machine has 8192 MiB.", "Remove it with: omakai model remove qwen-24gib"]);

    let no_capyctl = Machine { capyctl: Some(Missing::Program), ..Machine::default() };
    let steps = browse::next_steps(&load("sglang/frognano"), &no_capyctl);
    assert_eq!(steps[0], "It needs Keystone (formerly CapyCTL), which is not installed. Set it up with: omakai model setup");

    let by_hand = recipe(&up, "llamacpp/by-hand", "name: by-hand\nengine: llamacpp\nmodel: Some-GGUF\n");
    let steps = browse::next_steps(&Recipe::load(&by_hand, "community").unwrap(), &machine);
    assert!(steps[0].starts_with("This recipe does not say how to fetch its model, and Omakai cannot fetch it for you. See ") && steps[0].ends_with("deployment.yaml"), "{steps:?}");
}

#[tokio::test]
async fn capyctl_is_asked_for_its_engines() {
    assert_eq!(parse_engines(r#"{"engines":[{"profile":"vllm","host":"a"},{"profile":"llamacpp","host":"a"},{"profile":"vllm","host":"b"}]}"#), Some(vec!["llamacpp".into(), "vllm".into()]));
    assert_eq!(parse_engines(r#"[{"name":"llamacpp"}]"#), Some(vec!["llamacpp".into()]));
    // As CapyCTL 0.2.3 really answers: the engine is called `engine`.
    let real = r#"{"api_version":"1","engines":[{"custom":true,"deep_park":"disabled","deployments":["qwen4-35b-a3b-8gib"],"engine":"llamacpp","executable":"/opt/llama/bin/llama-server","fingerprint":{"state":"measured","version":"1.1.1"},"host":"box"}]}"#;
    assert_eq!(parse_engines(real), Some(vec!["llamacpp".into()]));
    assert_eq!(parse_engines(r#"{"engines":[]}"#), Some(vec![]));
    assert_eq!(parse_engines("PROFILE  SOURCE\nvllm  engines.yaml\n"), None, "a table is not an answer");

    let tmp = tempfile::tempdir().unwrap();
    let d = dirs(tmp.path());
    let stub = Stub::new();
    let mut config = Config::default();
    config.capyctl.binary = stub.binary();
    // A CapyCTL that cannot list engines: unknown, which rules nothing out.
    assert_eq!(Capyctl::new(&config.capyctl).engines().await, None);
    let machine = Machine::detect(&config, &d).await;
    assert_eq!((machine.capyctl, machine.engines.clone()), (None, None));

    stub.set_engines(&["llamacpp"]);
    install_recipe("recipe-indexed", &d.user_recipes());
    let machine = Machine::detect(&config, &d).await;
    assert_eq!((machine.engines.clone(), machine.have.clone()), (Some(vec!["llamacpp".into()]), vec!["tiny-indexed".to_string()]));
    let found = browse::scan(&source(tmp.path()), "community");
    let waiting: Vec<String> = browse::rows(&found, &machine).into_iter().filter(|r| r.info.needs_setup.is_some()).map(|r| r.info.name).collect();
    assert_eq!(waiting, ["frognano", "gemma-fp8"]);
    // A recipe that brings its own engine (a manifest) registers it when first used.
    let custom = Recipe::load(&install_recipe("recipe-fast", tmp.path()), "community").unwrap();
    assert_eq!(machine.lacks(&custom), None);

    config.capyctl.binary = "/nonexistent/capyctl".into();
    let machine = Machine::detect(&config, &d).await;
    assert_eq!((machine.capyctl, machine.engines), (Some(Missing::Program), None));
}
