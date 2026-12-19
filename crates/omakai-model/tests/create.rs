//! Writing a recipe for a model on Hugging Face: the rule that sizes it, what it refuses,
//! and that what is written loads as a recipe Keystone fetches by itself.

use omakai_model::create::{self, NewRecipe};
use omakai_model::recipe::{Dirs, Hardware, Weights};

const REV: &str = "41e8a94d15d62070b36cf4553a0250717ecf46b8";

fn eight_gb() -> Hardware {
    Hardware { gpu_mib: Some(8192), ram_mib: Some(32768) }
}

fn new(name: &str, repo: &str, file: &str, size_mib: u32) -> NewRecipe {
    NewRecipe {
        name: name.into(),
        repo: repo.into(),
        file: file.into(),
        revision: REV.into(),
        size_mib,
        context_tokens: create::DEFAULT_CONTEXT,
        cpu_moe_layers: None,
        extra_args: vec![],
        description: None,
    }
}

fn dirs(root: &std::path::Path) -> Dirs {
    Dirs { config: root.join("config"), data: root.join("data"), share: root.join("share"), cache: root.join("cache") }
}

#[test]
fn a_model_that_fits_the_gpu_goes_there_whole() {
    let plan = create::plan(&new("qwen3-8b-q4", "unsloth/Qwen3-8B-GGUF", "Qwen3-8B-Q4_K_M.gguf", 4800), &eight_gb()).unwrap();
    // 4800 weights + 1024 cache for 32k + 1024 buffers, under 8 GiB less 1 GiB.
    assert_eq!((plan.gpu_mib, plan.ram_mib, plan.cpu_moe_layers), (6848, 4096, None));
    assert!(plan.deployment.contains("resources: {gpu: 6848MiB, ram: 4096MiB}"), "{}", plan.deployment);
    assert!(!plan.deployment.contains("--n-cpu-moe"), "{}", plan.deployment);
    assert!(plan.deployment.contains("    repo: unsloth/Qwen3-8B-GGUF\n    revision: 41e8a94d15d62070b36cf4553a0250717ecf46b8\n    files:\n      - Qwen3-8B-Q4_K_M.gguf\n"), "{}", plan.deployment);
    assert!(plan.index.contains("Written by Omakai, not measured.") && !plan.index.contains("tool_call_score") && !plan.index.contains("[download]"), "{}", plan.index);
}

#[test]
fn a_mixture_of_experts_too_large_for_the_gpu_keeps_its_experts_in_ram() {
    let plan = create::plan(&new("gpt-oss-20b", "ggml-org/gpt-oss-20b-GGUF", "gpt-oss-20b-MXFP4.gguf", 11552), &eight_gb()).unwrap();
    assert_eq!((plan.gpu_mib, plan.ram_mib, plan.cpu_moe_layers), (7168, 15648, Some(create::ALL_EXPERT_LAYERS)));
    assert!(plan.deployment.contains("    - --n-cpu-moe\n    - \"999\"\n"), "{}", plan.deployment);
    // An active-parameter mark in the name says the same, and a number given is used.
    let mut asked = new("qwen-moe", "unsloth/Qwen3-30B-A3B-GGUF", "Qwen3-30B-A3B-Q4_K_M.gguf", 17000);
    assert_eq!(create::plan(&asked, &eight_gb()).unwrap().cpu_moe_layers, Some(999));
    asked.cpu_moe_layers = Some(20);
    assert!(create::plan(&asked, &eight_gb()).unwrap().deployment.contains("    - --n-cpu-moe\n    - \"20\"\n"));
}

#[test]
fn what_would_not_start_is_refused_with_the_numbers() {
    let dense = format!("{:#}", create::plan(&new("big", "org/Dense-32B-GGUF", "Dense-32B-Q4_K_M.gguf", 19000), &eight_gb()).unwrap_err());
    assert!(dense.contains("does not fit") && dense.contains("7168 MiB") && dense.contains("recipe__browse"), "{dense}");
    let small_ram = Hardware { gpu_mib: Some(8192), ram_mib: Some(8192) };
    let ram = format!("{:#}", create::plan(&new("moe", "org/M-30B-A3B-GGUF", "M-30B-A3B-Q4.gguf", 17000), &small_ram).unwrap_err());
    assert!(ram.contains("RAM") && ram.contains("8192 MiB"), "{ram}");
    let unknown = format!("{:#}", create::plan(&new("x", "org/X-GGUF", "x.gguf", 1000), &Hardware::default()).unwrap_err());
    assert!(unknown.contains("cannot tell how much GPU memory"), "{unknown}");
}

#[test]
fn only_performance_options_are_written() {
    let mut ok = new("tuned", "org/X-GGUF", "x.gguf", 1000);
    ok.extra_args = ["--temp", "0.7", "--top-k=40", "--reasoning", "off", "--batch-size", "1024", "--cache-type-k", "q4_0"].map(String::from).to_vec();
    let plan = create::plan(&ok, &eight_gb()).unwrap();
    assert!(plan.deployment.contains("    - --temp\n    - \"0.7\"\n") && plan.deployment.contains("    - --top-k\n    - \"40\"\n"), "{}", plan.deployment);
    assert!(plan.deployment.contains("    - --batch-size\n    - \"1024\"\n") && !plan.deployment.contains("\"2048\""), "the later one counts: {}", plan.deployment);
    assert!(!plan.deployment.contains("kv_cache_dtype"), "a cache type given replaces the default: {}", plan.deployment);

    for bad in [
        vec!["--host", "0.0.0.0"],
        vec!["--port", "80"],
        vec!["--rpc", "10.0.0.1:50052"],
        vec!["--model-url", "https://example.com/x.gguf"],
        vec!["--lora", "/tmp/x.gguf"],
        vec!["--chat-template-file", "/tmp/t.jinja"],
        vec!["--mmproj", "x.gguf"],
        vec!["--temp", "9"],
        vec!["--flash-attn", "on; rm -rf ~"],
        vec!["--jinja=1"],
        vec!["--n-cpu-moe", "4"],
        vec!["--top-p"],
    ] {
        let mut asked = new("tuned", "org/X-GGUF", "x.gguf", 1000);
        asked.extra_args = bad.iter().map(|s| s.to_string()).collect();
        assert!(create::plan(&asked, &eight_gb()).is_err(), "{bad:?} was let through");
    }
}

#[test]
fn names_sources_and_revisions_are_plain() {
    for (name, repo, file, revision) in [
        ("../up", "org/X-GGUF", "x.gguf", REV),
        ("Upper", "org/X-GGUF", "x.gguf", REV),
        ("ok", "org/../X", "x.gguf", REV),
        ("ok", "just-a-name", "x.gguf", REV),
        ("ok", "org/X-GGUF", "../x.gguf", REV),
        ("ok", "org/X-GGUF", "x.bin", REV),
        ("ok", "org/X-GGUF", "x.gguf", "main"),
        ("ok", "org/X-GGUF", "x.gguf", "41E8A94D15D62070B36CF4553A0250717ECF46B8"),
    ] {
        let mut asked = new(name, repo, file, 1000);
        asked.revision = revision.into();
        assert!(create::plan(&asked, &eight_gb()).is_err(), "{name} {repo} {file} {revision}");
    }
    assert_eq!(create::parts("Q/M-00001-of-00003.gguf"), ["Q/M-00001-of-00003.gguf", "Q/M-00002-of-00003.gguf", "Q/M-00003-of-00003.gguf"]);
    assert_eq!(create::parts("M-00002-of-00003.gguf"), ["M-00002-of-00003.gguf"]);
    assert_eq!(create::parts("model.gguf"), ["model.gguf"]);
}

#[test]
fn a_written_recipe_loads_is_never_suggested_and_takes_no_name_already_there() {
    let tmp = tempfile::tempdir().unwrap();
    let d = dirs(tmp.path());
    let plan = create::plan(&new("split-model", "org/Split-GGUF", "Q4/Split-00001-of-00002.gguf", 4000), &eight_gb()).unwrap();
    let recipe = create::write(&d, &[], "split-model", &plan).unwrap();
    assert_eq!((recipe.source.as_str(), recipe.weights.clone()), ("user", Weights::Keystone));
    assert_eq!((recipe.download_command.clone(), recipe.manifest.clone(), recipe.tool_call_score.clone()), (None, None, None));
    assert!(recipe.optional && recipe.description.ends_with("Written by Omakai, not measured."), "{}", recipe.description);
    assert_eq!((recipe.gpu_mib, recipe.ram_mib, recipe.context_tokens), (Some(plan.gpu_mib), Some(plan.ram_mib), Some(32768)));
    let text = std::fs::read_to_string(&recipe.deployment_file).unwrap();
    assert!(text.contains("      - Q4/Split-00002-of-00002.gguf\n") && text.contains("gguf_file: Q4/Split-00001-of-00002.gguf"), "{text}");
    assert!(!d.user_recipes().join(".writing-split-model").exists());
    let info = recipe.info(&eight_gb(), false);
    assert_eq!(omakai_model::recommended(&[info]), None, "a written recipe is never the one suggested");

    let again = format!("{:#}", create::write(&d, &[], "split-model", &plan).unwrap_err());
    assert!(again.contains("already there") && again.contains("another name"), "{again}");
    // Nor the name of one that ships or came from a repository.
    std::fs::create_dir_all(d.share.join("recipes/shipped-one")).unwrap();
    std::fs::write(d.share.join("recipes/shipped-one/deployment.yaml"), "name: shipped-one\nengine: llamacpp\n").unwrap();
    assert!(format!("{:#}", create::destination(&d, &[], "shipped-one").unwrap_err()).contains("A shipped recipe named shipped-one"));
}

#[test]
fn a_hugging_face_listing_is_checked_and_sized() {
    let body = serde_json::json!({
        "sha": REV,
        "siblings": [
            {"rfilename": "README.md", "size": 10},
            {"rfilename": "Q4/M-00001-of-00002.gguf", "size": 5_000_000_000u64},
            {"rfilename": "Q4/M-00002-of-00002.gguf", "size": 3_000_000_000u64},
            {"rfilename": "small.gguf", "lfs": {"size": 1_048_576}},
            {"rfilename": "../escape.gguf", "size": 1}
        ]
    });
    let listing = omakai_model::hf::parse("org/M-GGUF", &body).unwrap();
    assert_eq!(listing.revision, REV);
    assert_eq!(listing.files.iter().map(|(f, _)| f.as_str()).collect::<Vec<_>>(), ["Q4/M-00001-of-00002.gguf", "Q4/M-00002-of-00002.gguf", "small.gguf"]);
    assert_eq!(listing.size_mib("small.gguf"), Some(1));
    assert_eq!(listing.size_mib("Q4/M-00001-of-00002.gguf"), Some(4769 + 2862));
    assert_eq!(listing.size_mib("missing.gguf"), None);
    assert!(omakai_model::hf::parse("org/M-GGUF", &serde_json::json!({"siblings": []})).is_err(), "no commit, no listing");
}
