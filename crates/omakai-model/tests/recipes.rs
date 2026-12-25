mod common;

use common::{FIXTURES, install_recipe};
use omakai_model::recipe::{Dirs, Hardware, Recipe, discover, parse_mib, yaml_scalars};
use std::path::Path;

fn dirs(root: &Path) -> Dirs {
    Dirs { config: root.join("config"), data: root.join("data"), share: root.join("share"), cache: root.join("cache") }
}

#[test]
fn recipe_without_index_reads_deployment_yaml() {
    let r = Recipe::load(Path::new(&format!("{FIXTURES}/recipe-fast")), "shipped").unwrap();
    assert_eq!(r.name, "inkling-2-mini-fast");
    assert_eq!(r.engine.as_deref(), Some("llamacpp-inkling-fast"));
    assert_eq!(r.context_tokens, Some(32768));
    assert_eq!(r.gpu_mib, Some(7850));
    assert_eq!(r.ram_mib, Some(13 * 1024));
    assert!(r.manifest.is_some());
    // Without an index, the comment that opens the deployment says what it is.
    assert!(r.description.starts_with("Inkling 2 Mini (26.4B looped MoE, 3.4B active) on llama.cpp"), "{}", r.description);
    assert!(r.description.chars().count() <= 163, "{}", r.description);
    assert_eq!(r.weights, omakai_model::recipe::Weights::ByHand("Inkling-2-Mini-GGUF".into()));
    assert_eq!((r.tokens_per_second, r.tool_call_score.clone(), r.download_mib), (None, None, None));
    assert!(r.downloaded());

    let info = r.info(&Hardware::default(), true);
    assert_eq!(info.name, "inkling-2-mini-fast");
    assert_eq!(info.source, "shipped");
    assert!(info.active && info.downloaded && info.unfit_reason.is_none());
}

#[test]
fn index_file_wins_over_deployment_yaml() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = install_recipe("recipe-indexed", tmp.path());
    let r = Recipe::load(&dir, "user").unwrap();
    assert_eq!(r.name, "tiny-indexed");
    assert_eq!(r.description, "Tiny test model");
    assert_eq!(r.context_tokens, Some(32768)); // index, not the 16384 in deployment.yaml
    assert_eq!(r.tokens_per_second, Some(41.5));
    assert_eq!(r.tool_call_score.as_deref(), Some("28/30"));
    assert_eq!((r.gpu_mib, r.ram_mib, r.download_mib), (Some(3100), Some(2048), Some(2400)));
    assert_eq!(r.download_command.as_deref(), Some("touch model.gguf"));
    // check_path is relative to the recipe directory.
    assert!(!r.downloaded());
    std::fs::write(dir.join("model.gguf"), "x").unwrap();
    assert!(r.downloaded());
}

#[test]
fn block_style_resources_without_index() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = install_recipe("recipe-indexed", tmp.path());
    std::fs::remove_file(dir.join("omakai.toml")).unwrap();
    let r = Recipe::load(&dir, "user").unwrap();
    assert_eq!((r.gpu_mib, r.ram_mib, r.context_tokens), (Some(3000), Some(2048), Some(16384)));
}

#[test]
fn broken_index_is_ignored_and_broken_recipe_is_skipped() {
    let tmp = tempfile::tempdir().unwrap();
    let d = dirs(tmp.path());
    let dir = install_recipe("recipe-indexed", &d.user_recipes());
    std::fs::write(dir.join("omakai.toml"), "context_tokens = [not toml").unwrap();
    let bad = d.user_recipes().join("bad");
    std::fs::create_dir_all(&bad).unwrap();
    std::fs::write(bad.join("deployment.yaml"), "kind: deployment\n").unwrap();

    let found = discover(&d, &[]);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].name, "tiny-indexed");
    assert_eq!(found[0].context_tokens, Some(16384));
}

#[test]
fn search_order_first_name_wins() {
    let tmp = tempfile::tempdir().unwrap();
    let d = dirs(tmp.path());
    let extra = tmp.path().join("extra");
    // The same recipe everywhere, plus the fast one shipped and in a cloned repo.
    install_recipe("recipe-indexed", &d.share.join("recipes"));
    install_recipe("recipe-indexed", &extra);
    install_recipe("recipe-fast", &d.share.join("recipes"));
    install_recipe("recipe-fast", &d.community_recipes().join("some-repo").join("recipes"));

    let found = discover(&d, std::slice::from_ref(&extra));
    let got: Vec<(&str, &str)> = found.iter().map(|r| (r.name.as_str(), r.source.as_str())).collect();
    assert_eq!(got, vec![("inkling-2-mini-fast", "community"), ("tiny-indexed", "shipped")]);

    install_recipe("recipe-indexed", &d.user_recipes());
    let found = discover(&d, &[extra]);
    assert_eq!(found[1].source, "user");
    assert!(found[1].dir.starts_with(d.user_recipes()));
}

#[test]
fn extra_dirs_are_listed_as_user() {
    let tmp = tempfile::tempdir().unwrap();
    let extra = tmp.path().join("extra");
    install_recipe("recipe-fast", &extra);
    let found = discover(&dirs(tmp.path()), &[extra]);
    assert_eq!(found[0].source, "user");
}

#[test]
fn fit_compares_gpu_and_ram() {
    let r = Recipe::load(Path::new(&format!("{FIXTURES}/recipe-fast")), "shipped").unwrap();
    assert_eq!(r.unfit_reason(&Hardware::default()), None, "unknown hardware fits");
    assert_eq!(r.unfit_reason(&Hardware { gpu_mib: Some(8192), ram_mib: Some(38000) }), None);
    let gpu = r.unfit_reason(&Hardware { gpu_mib: Some(4096), ram_mib: Some(38000) }).unwrap();
    assert!(gpu.contains("7850") && gpu.contains("4096") && gpu.contains("GPU"), "{gpu}");
    let ram = r.unfit_reason(&Hardware { gpu_mib: None, ram_mib: Some(8000) }).unwrap();
    assert!(ram.contains("13312") && ram.contains("8000") && ram.contains("RAM"), "{ram}");
    assert_eq!(r.info(&Hardware { gpu_mib: Some(4096), ram_mib: None }, false).unfit_reason, Some(gpu));
}

#[tokio::test]
async fn hardware_detection_uses_nvidia_smi_and_meminfo() {
    let tmp = tempfile::tempdir().unwrap();
    let smi = tmp.path().join("nvidia-smi");
    omakai_testkit::write_executable(&smi, "#!/bin/bash\necho \"$*\" > \"$(dirname \"$0\")/args\"\necho 4096\necho 8192\n");
    let meminfo = tmp.path().join("meminfo");
    std::fs::write(&meminfo, "MemTotal:       39845888 kB\nMemFree:        1000 kB\n").unwrap();

    let hw = Hardware::detect_with(&smi.to_string_lossy(), &meminfo).await;
    assert_eq!(hw, Hardware { gpu_mib: Some(8192), ram_mib: Some(38912) });
    assert_eq!(std::fs::read_to_string(tmp.path().join("args")).unwrap().trim(), "--query-gpu=memory.total --format=csv,noheader,nounits");

    // Neither present: unknown, not an error.
    let hw = Hardware::detect_with("/nonexistent/nvidia-smi", Path::new("/nonexistent/meminfo")).await;
    assert_eq!(hw, Hardware::default());
}

#[test]
fn sizes_and_yaml_scalars() {
    assert_eq!(parse_mib("7850MiB"), Some(7850));
    assert_eq!(parse_mib("13GiB"), Some(13312));
    assert_eq!(parse_mib("1.5 GiB"), Some(1536));
    assert_eq!(parse_mib("512M"), Some(512));
    assert_eq!(parse_mib("lots"), None);

    let y = yaml_scalars("a: 1 # c\nb:\n  c: \"x # y\"\n  d: {e: 1MiB, f: 'two'}\nlist:\n  - id: gpu0\ng: [1, 2]\nh: last\n");
    let get = |k: &str| y.get(k).map(String::as_str);
    assert_eq!(get("a"), Some("1"));
    assert_eq!(get("b.c"), Some("x # y"));
    assert_eq!(get("b.d.e"), Some("1MiB"));
    assert_eq!(get("b.d.f"), Some("two"));
    assert_eq!(get("h"), Some("last"));
    assert_eq!(get("g"), None);

    let manifest = yaml_scalars(&std::fs::read_to_string(format!("{FIXTURES}/recipe-fast/manifest.yaml")).unwrap());
    assert_eq!(manifest.get("environment").map(String::as_str), Some("/opt/llama.cpp/build/bin"));
}

/// The recipes that ship with Omakai, in the repository's `recipes/` directory.
const SHIPPED: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../recipes");

#[test]
fn the_shipped_recipes_load_and_say_what_they_need() {
    let dirs = omakai_model::recipe::recipe_dirs(Path::new(SHIPPED));
    assert!(!dirs.is_empty(), "no recipe under {SHIPPED}");
    for dir in dirs {
        let r = Recipe::load(&dir, "shipped").unwrap_or_else(|e| panic!("{}: {e:#}", dir.display()));
        assert!(!r.description.is_empty(), "{}: the picker needs a description", r.name);
        assert!(r.context_tokens.is_some() && r.gpu_mib.is_some() && r.ram_mib.is_some(), "{}: say what it needs", r.name);
        // Without both, a new install cannot fetch the model or tell that it has it.
        assert!(r.download_command.is_some() && r.check_path.is_some() && r.download_mib.is_some(), "{}: say how to download it", r.name);
        if let Some(script) = r.download_command.as_deref().and_then(|c| c.strip_prefix("bash ")) {
            assert!(dir.join(script).is_file(), "{}: {script} is not in the recipe", r.name);
        }
    }
}

#[test]
fn the_shipped_gemma4_recipe_fits_an_8_gb_gpu_and_16_gb_ram() {
    let r = Recipe::load(&Path::new(SHIPPED).join("gemma4-26b-8gib"), "shipped").unwrap();
    assert_eq!(r.name, "gemma4-26b-8gib");
    assert_eq!(r.engine.as_deref(), Some("llamacpp"));
    assert_eq!(r.context_tokens, Some(32768));
    assert!(r.unfit_reason(&Hardware { gpu_mib: Some(8192), ram_mib: Some(16 * 1024) }).is_none());
    assert!(r.unfit_reason(&Hardware { gpu_mib: Some(6144), ram_mib: Some(16 * 1024) }).is_some());
    assert!(r.unfit_reason(&Hardware { gpu_mib: Some(8192), ram_mib: Some(12 * 1024) }).is_some());
}

#[test]
fn the_gemma4_recipe_is_optional_and_never_the_one_suggested_or_started() {
    use omakai_model::{built_in_default, recommended};
    let hw = Hardware { gpu_mib: Some(8192), ram_mib: Some(32 * 1024) };
    let load = |name: &str| Recipe::load(&Path::new(SHIPPED).join(name), "shipped").unwrap();
    let (gemma, qwen) = (load("gemma4-26b-8gib"), load("qwen4-35b-a3b-iq1s-8gib"));
    assert!(gemma.optional && !qwen.optional);
    // Both fit this machine and Gemma sorts first by name: the other one is still suggested.
    let mut rows = vec![gemma.info(&hw, false), qwen.info(&hw, false)];
    assert_eq!(recommended(&rows), Some(1));
    // Even when Gemma is the only one downloaded, it is not started unasked.
    rows[0].downloaded = true;
    rows[1].downloaded = false;
    assert_eq!(recommended(&rows), Some(1));
    assert_eq!(built_in_default(&rows), None);
    // Alone, it is still not suggested.
    assert_eq!(recommended(&rows[..1]), None);
}

#[test]
fn the_shipped_qwen4_recipe_fits_an_8_gb_gpu_and_no_smaller_one() {
    let r = Recipe::load(&Path::new(SHIPPED).join("qwen4-35b-a3b-iq1s-8gib"), "shipped").unwrap();
    assert_eq!(r.name, "qwen4-35b-a3b-8gib");
    assert_eq!(r.engine.as_deref(), Some("llamacpp"));
    assert_eq!(r.context_tokens, Some(32768));
    assert!(r.unfit_reason(&Hardware { gpu_mib: Some(8192), ram_mib: Some(32 * 1024) }).is_none());
    assert!(r.unfit_reason(&Hardware { gpu_mib: Some(6144), ram_mib: Some(32 * 1024) }).is_some());
    assert!(r.unfit_reason(&Hardware { gpu_mib: Some(8192), ram_mib: Some(16 * 1024) }).is_some());
}

#[test]
fn the_shipped_qwen4_12gib_recipe_fits_a_12_gb_gpu_and_is_recommended_over_8gib_there() {
    use omakai_model::recommended;
    let load = |dir: &str| Recipe::load(&Path::new(SHIPPED).join(dir), "shipped").unwrap();
    let r12 = load("qwen4-35b-a3b-iq1s-12gib");
    let r8 = load("qwen4-35b-a3b-iq1s-8gib");
    assert_eq!(r12.name, "qwen4-35b-a3b-12gib");
    assert_eq!(r12.engine.as_deref(), Some("llamacpp"));
    assert_eq!(r12.context_tokens, Some(32768));
    assert!(!r12.optional);
    // Real 16 GB Linux machines report MemTotal around 15,200–15,950 MiB.
    let hw12 = Hardware { gpu_mib: Some(12 * 1024), ram_mib: Some(15_500) };
    let hw8 = Hardware { gpu_mib: Some(8 * 1024), ram_mib: Some(24 * 1024) };
    assert!(r12.unfit_reason(&hw12).is_none());
    assert!(r12.unfit_reason(&hw8).is_some());
    assert!(r12.unfit_reason(&Hardware { gpu_mib: Some(12 * 1024), ram_mib: Some(12_000) }).is_some());

    // On a 12 GB+ GPU where both fit, the 12 GiB recipe is recommended over the 8 GiB one.
    let hw16 = Hardware { gpu_mib: Some(16 * 1024), ram_mib: Some(32 * 1024) };
    let rows16 = vec![r8.info(&hw16, false), r12.info(&hw16, false)];
    assert_eq!(recommended(&rows16), Some(1));
    // On an 8 GB GPU, the 12 GiB recipe does not fit and the 8 GiB recipe is recommended.
    let rows8 = vec![r8.info(&hw8, false), r12.info(&hw8, false)];
    assert_eq!(recommended(&rows8), Some(0));
}

#[test]
fn the_shipped_dondon_q2ks_recipes_are_optional_and_fit_their_tiers() {
    use omakai_model::{built_in_default, recommended};
    let load = |dir: &str| Recipe::load(&Path::new(SHIPPED).join(dir), "shipped").unwrap();
    let r12 = load("qwen4-35b-a3b-iq1s-12gib");
    let r8 = load("qwen4-35b-a3b-iq1s-8gib");
    let d12 = load("qwen4-35b-a3b-dondon-q2ks-12gib");
    let d8 = load("qwen4-35b-a3b-dondon-q2ks-8gib");
    assert_eq!(d12.name, "qwen4-35b-a3b-dondon-q2ks-12gib");
    assert_eq!(d8.name, "qwen4-35b-a3b-dondon-q2ks-8gib");
    assert!(d12.optional && d8.optional);
    // Both dondon recipes share the same check_path on disk.
    assert!(d12.check_path.is_some());
    assert_eq!(d12.check_path, d8.check_path);
    // Real 16 GB Linux machines report MemTotal around 15,200–15,950 MiB.
    let hw12 = Hardware { gpu_mib: Some(12 * 1024), ram_mib: Some(15_500) };
    let hw8 = Hardware { gpu_mib: Some(8 * 1024), ram_mib: Some(24 * 1024) };
    assert!(d12.unfit_reason(&hw12).is_none());
    assert!(d12.unfit_reason(&hw8).is_some());
    assert!(d12.unfit_reason(&Hardware { gpu_mib: Some(12 * 1024), ram_mib: Some(12_000) }).is_some());
    assert!(d8.unfit_reason(&hw8).is_none());
    assert!(d8.unfit_reason(&Hardware { gpu_mib: Some(6 * 1024), ram_mib: Some(24 * 1024) }).is_some());
    assert!(d8.unfit_reason(&Hardware { gpu_mib: Some(8 * 1024), ram_mib: Some(16 * 1024) }).is_some());
    // Optional recipes are never suggested or started unasked.
    let opt_only = vec![d12.info(&hw12, false), d8.info(&hw12, false)];
    assert_eq!(recommended(&opt_only), None);
    assert_eq!(built_in_default(&opt_only), None);
    // When all four Qwen4 recipes are present, recommended still picks the non-optional defaults.
    let all_12 = vec![d12.info(&hw12, false), d8.info(&hw12, false), r8.info(&hw12, false), r12.info(&hw12, false)];
    assert_eq!(recommended(&all_12), Some(3));
    let all_8 = vec![d12.info(&hw8, false), d8.info(&hw8, false), r8.info(&hw8, false), r12.info(&hw8, false)];
    assert_eq!(recommended(&all_8), Some(2));
}

fn row(name: &str, provider: &str, source: &str, downloaded: bool, fits: bool) -> omakai_core::proto::RecipeInfo {
    omakai_core::proto::RecipeInfo {
        name: name.into(),
        provider: provider.into(),
        source: source.into(),
        downloaded,
        unfit_reason: (!fits).then(|| "needs more memory".to_string()),
        ..Default::default()
    }
}

#[test]
fn the_recommended_model_is_a_shipped_recipe_that_fits_else_an_omarchy_model_that_is_set_up() {
    use omakai_model::recommended;
    let shipped = row("qwen", "keystone", "shipped", false, true);
    let mine = row("mine", "keystone", "user", true, true);
    let omarchy = row("inkling", "omarchy", "shipped", true, true);
    let rows = [mine.clone(), omarchy.clone(), shipped.clone()];
    assert_eq!(recommended(&rows), Some(2), "a shipped recipe that fits, downloaded or not");

    let too_big = row("qwen", "keystone", "shipped", false, false);
    assert_eq!(recommended(&[mine.clone(), omarchy.clone(), too_big.clone()]), Some(1), "it does not fit: Omarchy's model that is set up");
    let not_set_up = row("inkling", "omarchy", "shipped", false, true);
    assert_eq!(recommended(&[mine.clone(), not_set_up, too_big]), None, "the user's own recipes are theirs to choose");

    let other = row("a-first-by-name", "keystone", "shipped", false, true);
    let ready = row("qwen", "keystone", "shipped", true, true);
    assert_eq!(recommended(&[other, ready]), Some(1), "one that is already downloaded comes first");
}

#[test]
fn nothing_is_started_by_default_that_would_have_to_be_downloaded() {
    use omakai_model::built_in_default;
    let shipped = |downloaded| row("qwen", "keystone", "shipped", downloaded, true);
    let omarchy = |downloaded| row("inkling", "omarchy", "shipped", downloaded, true);
    assert_eq!(built_in_default(&[shipped(true), omarchy(true)]).as_deref(), Some("keystone:qwen"));
    assert_eq!(built_in_default(&[shipped(false), omarchy(true)]).as_deref(), Some("omarchy:inkling"), "the recommended one is not here yet");
    assert_eq!(built_in_default(&[shipped(false), omarchy(false)]), None);
    assert_eq!(built_in_default(&[row("mine", "keystone", "user", true, true)]), None, "never the user's own without being told");
    assert_eq!(built_in_default(&[]), None);
}

#[test]
fn a_recipe_that_waits_for_keystone_is_suggested_and_never_started() {
    use omakai_model::{built_in_default, recommended};
    let waiting = omakai_core::proto::RecipeInfo { needs_setup: Some("needs Keystone, which is not installed".into()), ..row("qwen", "keystone", "shipped", true, true) };
    let omarchy = row("inkling", "omarchy", "shipped", true, true);
    assert_eq!(recommended(&[omarchy.clone(), waiting.clone()]), Some(1), "it is what this machine should run once Keystone is there");
    assert_eq!(built_in_default(&[omarchy, waiting.clone()]).as_deref(), Some("omarchy:inkling"), "what can start now is started instead");
    assert_eq!(built_in_default(&[waiting]), None);
}
