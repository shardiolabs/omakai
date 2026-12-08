mod common;

use common::{FIXTURES, install_recipe, make_executable};
use omakai_model::recipe::{Dirs, Hardware, Recipe, discover, parse_mib, yaml_scalars};
use std::path::Path;

fn dirs(root: &Path) -> Dirs {
    Dirs { config: root.join("config"), data: root.join("data"), share: root.join("share") }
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
    // The rest is unknown.
    assert_eq!(r.description, "");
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
    std::fs::write(&smi, "#!/bin/bash\necho \"$*\" > \"$(dirname \"$0\")/args\"\necho 4096\necho 8192\n").unwrap();
    make_executable(&smi);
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
