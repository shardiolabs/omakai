mod common;

use common::{FIXTURES, Stub, install_recipe};
use omakai_core::config::CapyctlConfig;
use omakai_model::capyctl::{Capyctl, read_api_key};
use omakai_model::recipe::Recipe;
use std::path::Path;

fn capyctl(stub: &Stub) -> Capyctl {
    Capyctl::new(&CapyctlConfig { binary: stub.binary(), ..Default::default() })
}

fn fast() -> Recipe {
    Recipe::load(Path::new(&format!("{FIXTURES}/recipe-fast")), "shipped").unwrap()
}

#[tokio::test]
async fn list_parses_the_real_output() {
    let stub = Stub::new();
    let list = capyctl(&stub).list().await.unwrap();
    let got: Vec<_> = list.iter().map(|d| (d.name.as_str(), d.observed_state.as_str(), d.ready_instances, d.context_tokens)).collect();
    assert_eq!(
        got,
        vec![
            ("inkling-2-mini-fast", "stopped", 0, Some(32768)),
            ("inkling-2-mini-long", "stopped", 0, Some(81920)),
            ("inkling-2-mini-max", "stopped", 0, Some(300032)),
        ]
    );
    assert!(!list[0].is_up());
    assert_eq!(stub.log(), vec!["list deployments --json"]);
}

#[tokio::test]
async fn list_parses_capyctl_0_2_output_too() {
    let stub = Stub::new();
    stub.set_list(&std::fs::read_to_string(format!("{FIXTURES}/capyctl-0.2-list-deployments.json")).unwrap());
    let list = capyctl(&stub).list().await.unwrap();
    let got: Vec<_> = list.iter().map(|d| (d.name.as_str(), d.observed_state.as_str(), d.ready_instances, d.context_tokens)).collect();
    assert_eq!(
        got,
        vec![
            ("inkling-2-mini-fast", "stopped", 0, Some(32768)),
            ("inkling-2-mini-long", "stopped", 0, Some(81920)),
            ("inkling-2-mini-max", "stopped", 0, Some(300032)),
        ]
    );
    assert!(list.iter().all(|d| !d.is_up() && !d.is_ready()));
}

#[tokio::test]
async fn stop_waits_until_the_deployment_is_seen_stopped() {
    let stub = Stub::new();
    stub.set_deployments(&[("m", "running", 1, 4096)]);
    // CapyCTL accepts the stop at once; the model is still loaded for two more looks.
    stub.flag("stop-polls-m", "2");
    capyctl(&stub).stop("m").await.unwrap();
    assert_eq!(stub.log(), vec!["stop deployment m", "list deployments --json", "list deployments --json", "list deployments --json"]);
    assert!(!capyctl(&stub).list().await.unwrap()[0].is_up());
}

#[tokio::test]
async fn stop_that_never_finishes_is_reported_not_called_done() {
    let stub = Stub::new();
    stub.set_deployments(&[("m", "running", 1, 4096)]);
    stub.flag("stop-polls-m", "100000");
    let c = Capyctl::new(&CapyctlConfig { binary: stub.binary(), stop_timeout_secs: 0, ..Default::default() });
    let err = format!("{:#}", c.stop("m").await.unwrap_err());
    assert!(err.contains("still `running`") && err.contains("stop_timeout_secs") && err.contains("do not shut CapyCTL down"), "{err}");
}

#[tokio::test]
async fn server_config_is_passed_to_every_command() {
    let stub = Stub::new();
    let c = Capyctl::new(&CapyctlConfig { binary: stub.binary(), server_config: Some("/etc/capy/server.yaml".into()), ..Default::default() });
    c.list().await.unwrap();
    c.start("a").await.unwrap();
    c.stop("a").await.unwrap();
    assert_eq!(
        stub.log(),
        vec![
            "list deployments --json --config /etc/capy/server.yaml",
            "start deployment a --wait --config /etc/capy/server.yaml",
            "stop deployment a --config /etc/capy/server.yaml",
            // The stop is only done once the deployment is seen stopped (or gone).
            "list deployments --json --config /etc/capy/server.yaml",
        ]
    );
}

#[tokio::test]
async fn runtime_retained_is_fixed_with_one_stop_and_restart() {
    let stub = Stub::new();
    stub.flag("retained-once-m", "");
    capyctl(&stub).start("m").await.unwrap();
    assert_eq!(stub.acts(), vec!["start deployment m --wait", "stop deployment m", "start deployment m --wait"]);
}

#[tokio::test]
async fn start_exit_codes_are_explained() {
    for (code, needle) in [("4", "no room"), ("13", "failed to launch"), ("10", "in time"), ("15", "capyctl start host")] {
        let stub = Stub::new();
        stub.flag("start-exit-m", code);
        let err = format!("{:#}", capyctl(&stub).start("m").await.unwrap_err());
        assert!(err.contains(needle), "exit {code}: {err}");
        assert!(err.contains("start failed"), "keeps CapyCTL's own words: {err}");
    }
}

/// CapyCTL fetches a model its deployment names on Hugging Face, and stops waiting before a
/// large one has arrived. That is a download still running, not a model that failed.
#[tokio::test]
async fn a_model_capyctl_is_still_downloading_is_said_to_be_that() {
    let stub = Stub::new();
    stub.flag("start-says-m", "error: model_source_pending: the model source is still downloading\n");
    let err = format!("{:#}", capyctl(&stub).start("m").await.unwrap_err());
    assert!(err.contains("CapyCTL is still downloading the model for m") && err.contains("Run `omakai model use m` again"), "{err}");
    assert!(err.contains("capyctl status deployment m"), "{err}");
}

/// A recipe from elsewhere may name an engine this CapyCTL does not have.
#[tokio::test]
async fn an_engine_capyctl_does_not_have_is_named_with_the_way_to_register_it() {
    let stub = Stub::new();
    stub.flag("deploy-says", "error: profile_not_published: no allowed host publishes vllm\n");
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("fp8");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("deployment.yaml"), "name: gemma-fp8\nengine: vllm\nmodel: {hf: org/gemma@abc}\n").unwrap();
    let recipe = Recipe::load(&dir, "community").unwrap();
    let err = format!("{:#}", capyctl(&stub).ensure_deployed(&recipe, &[], None).await.unwrap_err());
    assert!(err.contains("gemma-fp8 needs the engine `vllm`, which is not registered with CapyCTL"), "{err}");
    assert!(err.contains("capyctl engine add <path-to-the-engine> --name vllm") && err.contains("omakai model use gemma-fp8"), "{err}");
    assert!(err.contains("profile_not_published"), "keeps CapyCTL's own words: {err}");
}

#[tokio::test]
async fn management_unavailable_names_the_fix() {
    let stub = Stub::new();
    stub.flag("unavailable", "");
    let err = format!("{:#}", capyctl(&stub).list().await.unwrap_err());
    assert!(err.contains("server is not running"), "{err}");
    assert!(err.contains("omakai model setup") && err.contains("systemctl --user enable --now capyctl-standalone"), "{err}");
}

#[tokio::test]
async fn what_is_missing_is_the_program_or_its_server_and_nothing_when_it_answers() {
    use omakai_model::capyctl::{Missing, Program};
    let stub = Stub::new();
    assert_eq!(capyctl(&stub).missing().await, None);
    stub.flag("unavailable", "");
    assert_eq!(capyctl(&stub).missing().await, Some(Missing::Server(Program::Capyctl)));
    let config = omakai_core::config::CapyctlConfig { binary: "/nonexistent/capyctl".into(), ..Default::default() };
    assert_eq!(Capyctl::new(&config).missing().await, Some(Missing::Program));
    // The words a listing shows, and the command each one names. A new user meets the
    // program by its new name; a server that is down is named as the program found.
    assert_eq!(Missing::Program.needs(), "needs Keystone (formerly CapyCTL), which is not installed");
    assert_eq!(Missing::Server(Program::Keystone).needs(), "needs Keystone's server, which is not running");
    assert_eq!(Missing::Server(Program::Capyctl).needs(), "needs CapyCTL's server, which is not running");
    assert!(Missing::Program.fix().contains("omakai model setup"));
    let keystone = Missing::Server(Program::Keystone).fix();
    assert!(keystone.contains("omakai model setup") && keystone.contains("systemctl --user enable --now keystone-standalone"), "{keystone}");
    let capyctl = Missing::Server(Program::Capyctl).fix();
    assert!(capyctl.contains("omakai model setup") && capyctl.contains("systemctl --user enable --now capyctl-standalone"), "{capyctl}");
}

#[tokio::test]
async fn a_keystone_is_named_keystone_in_what_it_is_told_and_what_is_said() {
    use omakai_model::capyctl::{Missing, Program};
    let stub = Stub::new();
    // The same stub under the new name, beside its files.
    let keystone = Path::new(&stub.binary()).with_file_name("keystone");
    std::fs::copy(stub.binary(), &keystone).unwrap();
    let c = Capyctl::new(&CapyctlConfig { binary: keystone.display().to_string(), ..Default::default() });
    assert_eq!(c.program(), Program::Keystone);
    stub.flag("unavailable", "");
    assert_eq!(c.missing().await, Some(Missing::Server(Program::Keystone)));
    let err = format!("{:#}", c.list().await.unwrap_err());
    assert!(err.starts_with("Keystone's server is not running") && err.contains("systemctl --user enable --now keystone-standalone"), "{err}");
}

#[test]
fn the_program_is_looked_for_as_keystone_first_then_capyctl() {
    use omakai_model::capyctl::{Program, candidates};
    let home = Path::new("/h");
    let on_path = |names: &'static [&'static str]| move |name: &str| names.contains(&name).then(|| Path::new("/usr/bin").join(name));
    let shown = |found: Vec<std::path::PathBuf>| found.iter().map(|p| p.display().to_string()).collect::<Vec<_>>();

    // The default: Keystone on PATH, then where its installer puts it, then the same for CapyCTL.
    assert_eq!(
        shown(candidates("keystone", home, on_path(&["keystone", "capyctl"]))),
        ["/usr/bin/keystone", "/h/.local/bin/keystone", "/usr/bin/capyctl", "/h/.local/bin/capyctl"]
    );
    // A machine with only CapyCTL still finds it.
    assert_eq!(shown(candidates("keystone", home, on_path(&["capyctl"]))), ["/h/.local/bin/keystone", "/usr/bin/capyctl", "/h/.local/bin/capyctl"]);
    // `capyctl` written in the settings keeps CapyCTL first; Keystone is found after it.
    assert_eq!(shown(candidates("capyctl", home, on_path(&[]))), ["/h/.local/bin/capyctl", "/h/.local/bin/keystone"]);
    // A path is used as it is (with leading `~/` expanded); another name is only that name.
    assert_eq!(shown(candidates("/opt/capyctl/bin/capyctl", home, on_path(&["keystone"]))), ["/opt/capyctl/bin/capyctl"]);
    assert_eq!(shown(candidates("~/.local/bin/keystone", home, on_path(&["capyctl"]))), ["/h/.local/bin/keystone"]);
    assert_eq!(shown(candidates("ks", home, on_path(&["keystone"]))), ["/h/.local/bin/ks"]);

    assert_eq!(Program::of(Path::new("/h/.local/bin/keystone")), Program::Keystone);
    assert_eq!(Program::of(Path::new("/usr/bin/capyctl")), Program::Capyctl);
    assert_eq!((Program::Keystone.unit(), Program::Capyctl.unit()), ("keystone-standalone", "capyctl-standalone"));
    assert_eq!(Program::Keystone.credentials(home), Path::new("/h/.local/state/keystone/identity/credentials"));
    assert_eq!(Program::Capyctl.credentials(home), Path::new("/h/.local/state/capyctl/identity/credentials"));
}

#[tokio::test]
async fn missing_binary_says_how_to_fix_it() {
    let c = Capyctl::new(&CapyctlConfig { binary: "/nonexistent/capyctl".into(), ..Default::default() });
    let err = format!("{:#}", c.list().await.unwrap_err());
    assert!(err.contains("Keystone (formerly CapyCTL) was not found (looked for `/nonexistent/capyctl`)") && err.contains("[capyctl] binary"), "{err}");
}

#[tokio::test]
async fn existing_deployment_is_not_created_again() {
    let stub = Stub::new();
    let c = capyctl(&stub);
    let known = c.list().await.unwrap();
    assert!(!c.ensure_deployed(&fast(), &known, None).await.unwrap());
    assert_eq!(stub.log(), vec!["list deployments --json"]);
}

#[tokio::test]
async fn missing_deployment_registers_engine_then_deploys() {
    let stub = Stub::new();
    let recipe = fast();
    assert!(capyctl(&stub).ensure_deployed(&recipe, &[], None).await.unwrap());
    assert_eq!(
        stub.log(),
        vec![
            format!(
                "engine add --custom /opt/llama.cpp/build/bin/llama-server --name llamacpp-inkling-fast --manifest {FIXTURES}/recipe-fast/manifest.yaml --yes"
            ),
            format!("deploy model --file {FIXTURES}/recipe-fast/deployment.yaml"),
        ]
    );

    // An engine that is already registered does not stop the deploy.
    let stub = Stub::new();
    stub.flag("engine-exists", "");
    assert!(capyctl(&stub).ensure_deployed(&recipe, &[], None).await.unwrap());
    assert_eq!(stub.log().len(), 2);
}

#[tokio::test]
async fn recipe_without_manifest_only_deploys() {
    let stub = Stub::new();
    let tmp = tempfile::tempdir().unwrap();
    let recipe = Recipe::load(&install_recipe("recipe-indexed", tmp.path()), "user").unwrap();
    capyctl(&stub).ensure_deployed(&recipe, &[], None).await.unwrap();
    assert_eq!(stub.log(), vec![format!("deploy model --file {}", recipe.deployment_file.display())]);
}

#[test]
fn api_key_file_bare_or_json() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("key");
    let config = CapyctlConfig { api_key_file: Some(path.clone()), ..Default::default() };

    assert_eq!(read_api_key(&CapyctlConfig::default()).unwrap(), None);
    std::fs::write(&path, "sk-bare\n").unwrap();
    assert_eq!(read_api_key(&config).unwrap().as_deref(), Some("sk-bare"));
    std::fs::write(&path, "{\"api_key\": \"sk-json\", \"other\": 1}\n").unwrap();
    assert_eq!(read_api_key(&config).unwrap().as_deref(), Some("sk-json"));
    std::fs::write(&path, "{\"key\": \"x\"}").unwrap();
    assert!(read_api_key(&config).is_err());
    std::fs::remove_file(&path).unwrap();
    assert!(format!("{:#}", read_api_key(&config).unwrap_err()).contains("api_key_file"));
}
