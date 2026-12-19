mod common;

use common::{Fake, Resp, Stub, install_recipe, serve, text_chunk, tool_call_stream};
use omakai_core::{Agreement, Config, ModelManager, SwitchProgress};
use omakai_model::{Dirs, Hardware, manager_with, preferred_recipe};
use std::sync::Arc;
use tokio::sync::mpsc;

const FAST: &str = "inkling-2-mini-fast";
const LONG: &str = "inkling-2-mini-long";

struct World {
    /// Held so the directories outlive the test.
    _tmp: tempfile::TempDir,
    stub: Stub,
    dirs: Dirs,
    config: Config,
}

/// Two user recipes (fast, long), a stub keystone where `long` is serving, `fast` is
/// stopped and an unrelated deployment is running.
fn world(endpoint: &str) -> World {
    let tmp = tempfile::tempdir().unwrap();
    let dirs = Dirs { config: tmp.path().join("config"), data: tmp.path().join("data"), share: tmp.path().join("share"), cache: tmp.path().join("cache") };
    install_recipe("recipe-fast", &dirs.user_recipes());
    let long = dirs.user_recipes().join("long");
    std::fs::create_dir_all(&long).unwrap();
    std::fs::write(long.join("deployment.yaml"), format!("name: {LONG}\nengine: llamacpp\nengine_config:\n  context_length: 81920\n")).unwrap();

    let stub = Stub::new();
    stub.set_deployments(&[(FAST, "stopped", 0, 32768), (LONG, "running", 1, 81920), ("someone-elses", "running", 1, 4096)]);
    let key = tmp.path().join("key.json");
    std::fs::write(&key, r#"{"api_key":"sk-test"}"#).unwrap();

    let mut config = Config::default();
    config.keystone.binary = stub.binary();
    config.keystone.base_url = endpoint.to_string();
    config.keystone.api_key_file = Some(key);
    // No Omarchy local models here: `providers.rs` covers those.
    config.omarchy_models.binary = tmp.path().join("no-omarchy-models").to_string_lossy().to_string();
    World { _tmp: tmp, stub, dirs, config }
}

impl World {
    async fn manager(&self) -> Arc<dyn ModelManager> {
        manager_with(&self.config, self.dirs.clone(), Hardware::default()).await.unwrap()
    }
}

async fn switch(m: &Arc<dyn ModelManager>, recipe: &str) -> (anyhow::Result<omakai_proto::ActiveModel>, Vec<SwitchProgress>) {
    let (tx, mut rx) = mpsc::channel(64);
    let out = m.use_recipe(recipe, tx).await;
    let mut progress = vec![];
    while let Ok(p) = rx.try_recv() {
        progress.push(p);
    }
    (out, progress)
}

/// A switch by someone who was shown `download_ok` and agreed to it.
async fn switch_agreeing(m: &Arc<dyn ModelManager>, recipe: &str, download_ok: &str) -> (anyhow::Result<omakai_proto::ActiveModel>, Vec<SwitchProgress>) {
    let (tx, mut rx) = mpsc::channel(64);
    let agreed = Agreement { download: Some(download_ok.to_string()), engine: None };
    let out = m.use_recipe_allowing(recipe, &agreed, tx).await;
    let mut progress = vec![];
    while let Ok(p) = rx.try_recv() {
        progress.push(p);
    }
    (out, progress)
}

fn stages(progress: &[SwitchProgress]) -> Vec<&str> {
    let mut s: Vec<&str> = progress.iter().map(|p| p.stage.as_str()).collect();
    s.dedup();
    s
}

async fn tool_caller() -> Fake {
    let chunks = tool_call_stream("ping", "{\"message\":\"ok\"}");
    serve(vec![Resp::sse(&chunks.iter().map(String::as_str).collect::<Vec<_>>())]).await
}

async fn text_only() -> Fake {
    serve(vec![Resp::sse(&[
        &text_chunk("Sure! ping ok"),
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    ])])
    .await
}

#[tokio::test]
async fn manager_adopts_a_running_recipe_but_starts_nothing() {
    let w = world("http://127.0.0.1:1/v1");
    // Nothing recorded: the running known recipe is adopted.
    let m = w.manager().await;
    assert_eq!(m.active().await.unwrap().recipe, LONG);
    assert_eq!(m.active().await.unwrap().context_tokens, 81920);

    // Recorded recipe is stopped, nothing else of ours runs: no active model, and no start.
    std::fs::create_dir_all(&w.dirs.config).unwrap();
    std::fs::write(w.dirs.model_toml(), format!("recipe = \"{FAST}\"\n")).unwrap();
    w.stub.set_deployments(&[(FAST, "stopped", 0, 32768), (LONG, "stopped", 0, 81920)]);
    let m = w.manager().await;
    assert_eq!(m.active().await, None);
    let err = format!("{:#}", m.client().await.err().unwrap());
    assert!(err.contains("No model is running") && err.contains("omakai model use"), "{err}");
    assert!(w.stub.log().iter().all(|l| l.starts_with("list deployments")), "{:?}", w.stub.log());

    // The model comes up outside Omakai: client() notices.
    w.stub.set_deployments(&[(FAST, "running", 1, 32768)]);
    assert!(m.client().await.is_ok());
    assert_eq!(m.active().await.unwrap().recipe, FAST);
}

#[tokio::test]
async fn manager_works_without_keystone() {
    let mut w = world("http://127.0.0.1:1/v1");
    w.config.keystone.binary = "/nonexistent/keystone".into();
    let m = w.manager().await;
    assert_eq!(m.active().await, None);
    assert_eq!(m.list().await.unwrap().len(), 2);
}

/// What a new user has: Omakai's recipes on disk and no Keystone. The recipes are listed,
/// each saying what it waits for, and asking for one names the command to run.
#[tokio::test]
async fn recipes_are_listed_without_keystone_and_say_what_they_wait_for() {
    let mut w = world("http://127.0.0.1:1/v1");
    w.config.keystone.binary = "/nonexistent/keystone".into();
    let shipped = install_recipe("recipe-indexed", &w.dirs.share.join("recipes"));
    let m = w.manager().await;

    let list = m.list().await.unwrap();
    assert_eq!(list.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), [FAST, LONG, "tiny-indexed"]);
    for row in &list {
        assert_eq!(row.needs_setup.as_deref(), Some("needs Keystone, which is not installed"), "{}", row.name);
        assert_eq!(row.unfit_reason, None, "the machine can run it: that is another matter");
    }
    // The shipped recipe is still the one to suggest, and it is never started unasked.
    let tiny = list.iter().find(|r| r.name == "tiny-indexed").unwrap();
    assert!(tiny.recommended && tiny.source == "shipped");
    std::fs::write(shipped.join("model.gguf"), "").unwrap();
    let list = m.list().await.unwrap();
    assert!(list.iter().find(|r| r.name == "tiny-indexed").unwrap().downloaded);
    assert_eq!(omakai_model::built_in_default(&list), None);
    std::fs::remove_file(shipped.join("model.gguf")).unwrap();

    let (out, progress) = switch(&m, "tiny-indexed").await;
    let err = format!("{:#}", out.unwrap_err());
    assert!(!err.contains("There is no model named"), "{err}");
    assert!(err.contains("tiny-indexed needs Keystone, which is not installed") && err.contains("omakai model setup"), "{err}");
    assert!(progress.is_empty() && !shipped.join("model.gguf").exists(), "nothing was downloaded for a model that cannot run yet");
}

#[tokio::test]
async fn recipes_say_when_keystone_is_installed_and_its_server_is_not_running() {
    let w = world("http://127.0.0.1:1/v1");
    let m = w.manager().await;
    // Keystone answers: nothing waits, and the running model least of all.
    assert!(m.list().await.unwrap().iter().all(|r| r.needs_setup.is_none()));

    w.stub.flag("unavailable", "");
    let list = m.list().await.unwrap();
    let waits = |name: &str| list.iter().find(|r| r.name == name).unwrap().needs_setup.clone();
    assert_eq!(waits(FAST).as_deref(), Some("needs Keystone's server, which is not running"));
    assert_eq!(waits(LONG), None, "the model in use is not waiting for anything");
}

#[test]
fn preferred_recipe_is_recorded_then_default() {
    let w = world("http://127.0.0.1:1/v1");
    let mut config = w.config.clone();
    assert_eq!(preferred_recipe(&config, &w.dirs), None);
    config.model.default_recipe = Some("the-default".into());
    assert_eq!(preferred_recipe(&config, &w.dirs).as_deref(), Some("the-default"));
    std::fs::create_dir_all(&w.dirs.config).unwrap();
    std::fs::write(w.dirs.model_toml(), "recipe = \"recorded\"\n").unwrap();
    assert_eq!(preferred_recipe(&config, &w.dirs).as_deref(), Some("recorded"));
}

#[tokio::test]
async fn switch_stops_the_other_recipe_starts_checks_and_records() {
    let fake = tool_caller().await;
    let w = world(&fake.url);
    let m = w.manager().await;
    let (out, progress) = switch(&m, FAST).await;
    let active = out.unwrap();

    assert_eq!((active.recipe.as_str(), active.model.as_str(), active.context_tokens, active.location.as_str()), (FAST, FAST, 32768, "local"));
    assert_eq!(stages(&progress), vec!["stop", "start", "check"]);
    // The unrelated deployment is left alone; the existing deployment is not re-created.
    assert_eq!(w.stub.acts(), vec![format!("stop deployment {LONG}"), format!("start deployment {FAST} --wait")]);
    // The stop was followed by a look: the new model is not started while the old one is loaded.
    let log = w.stub.log();
    let stop = log.iter().position(|l| l.starts_with("stop deployment")).unwrap();
    assert_eq!(log[stop + 1], "list deployments --json");
    let recorded = std::fs::read_to_string(w.dirs.model_toml()).unwrap();
    assert!(recorded.contains(&format!("recipe = \"{FAST}\"")) && recorded.contains("provider = \"keystone\""), "{recorded}");
    assert_eq!(preferred_recipe(&w.config, &w.dirs), Some(format!("keystone:{FAST}")));
    assert_eq!(m.active().await, Some(active));

    let list = m.list().await.unwrap();
    assert_eq!(list.iter().map(|r| (r.name.as_str(), r.active)).collect::<Vec<_>>(), vec![(FAST, true), (LONG, false)]);
    assert_eq!((list[0].source.as_str(), list[0].provider.as_str()), ("user", "keystone"));

    // The check: one call, one tool, the recipe name as model, the key from the key file.
    let body: serde_json::Value = serde_json::from_str(&fake.requests.lock().unwrap()[0]).unwrap();
    assert_eq!(body["model"], FAST);
    assert_eq!(body["tools"].as_array().unwrap().len(), 1);
    assert!(fake.headers.lock().unwrap()[0].contains("authorization: bearer sk-test"));
    assert_eq!(fake.requests.lock().unwrap().len(), 1);

    // The client for the active model talks to the same endpoint.
    assert!(m.client().await.is_ok());
}

#[tokio::test]
async fn failed_check_goes_back_to_the_previous_recipe() {
    let fake = text_only().await;
    let w = world(&fake.url);
    let m = w.manager().await;
    let (out, progress) = switch(&m, FAST).await;
    let err = format!("{:#}", out.unwrap_err());

    assert!(err.contains("tool-call check"), "{err}");
    assert!(err.contains("Sure! ping ok"), "says what the model did instead: {err}");
    assert!(err.contains(&format!("Went back to {LONG}")), "{err}");
    assert_eq!(stages(&progress), vec!["stop", "start", "check", "rollback"]);
    assert_eq!(
        w.stub.acts(),
        [
            format!("stop deployment {LONG}"),
            format!("start deployment {FAST} --wait"),
            format!("stop deployment {FAST}"),
            format!("start deployment {LONG} --wait"),
        ]
    );
    assert_eq!(m.active().await.unwrap().recipe, LONG);
    assert!(!w.dirs.model_toml().exists(), "a failed switch is not recorded");
}

#[tokio::test]
async fn failed_start_goes_back_too() {
    let fake = tool_caller().await;
    let w = world(&fake.url);
    w.stub.flag(&format!("start-exit-{FAST}"), "13");
    let m = w.manager().await;
    let (out, progress) = switch(&m, FAST).await;
    let err = format!("{:#}", out.unwrap_err());
    assert!(err.contains("failed to launch") && err.contains(&format!("Went back to {LONG}")), "{err}");
    assert_eq!(stages(&progress), vec!["stop", "start", "rollback"]);
    assert_eq!(m.active().await.unwrap().recipe, LONG);
    assert!(fake.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn failed_check_with_nothing_to_go_back_to() {
    let fake = text_only().await;
    let w = world(&fake.url);
    w.stub.set_deployments(&[(FAST, "stopped", 0, 32768)]);
    let m = w.manager().await;
    let (out, _) = switch(&m, FAST).await;
    assert!(format!("{:#}", out.unwrap_err()).contains("No model is running now"));
    assert_eq!(m.active().await, None);
}

#[tokio::test]
async fn keystone_down_is_reported_before_anything_is_touched() {
    let w = world("http://127.0.0.1:1/v1");
    let m = w.manager().await;
    w.stub.flag("unavailable", "");
    let (out, _) = switch(&m, FAST).await;
    let err = format!("{:#}", out.unwrap_err());
    assert!(err.contains("needs Keystone's server, which is not running"), "{err}");
    assert!(err.contains("omakai model setup") && err.contains("systemctl --user enable --now keystone-standalone"), "{err}");
}

#[tokio::test]
async fn unknown_and_unfit_recipes_are_refused() {
    let w = world("http://127.0.0.1:1/v1");
    let m = manager_with(&w.config, w.dirs.clone(), Hardware { gpu_mib: Some(4096), ram_mib: None }).await.unwrap();
    let before = w.stub.log().len();

    let (out, _) = switch(&m, "nope").await;
    let err = format!("{:#}", out.unwrap_err());
    assert!(err.contains("nope") && err.contains(FAST) && err.contains(LONG), "{err}");

    let (out, _) = switch(&m, FAST).await;
    let err = format!("{:#}", out.unwrap_err());
    assert!(err.contains("does not fit") && err.contains("4096"), "{err}");
    assert_eq!(w.stub.log().len(), before, "keystone was not called");

    let list = m.list().await.unwrap();
    assert!(list[0].unfit_reason.as_deref().unwrap().contains("GPU"));
    assert_eq!(list[1].unfit_reason, None);
}

#[tokio::test]
async fn switch_downloads_and_creates_a_missing_deployment() {
    let fake = tool_caller().await;
    let w = world(&fake.url);
    let dir = install_recipe("recipe-indexed", &w.dirs.user_recipes());
    let m = w.manager().await;
    assert!(!m.list().await.unwrap().iter().find(|r| r.name == "tiny-indexed").unwrap().downloaded);

    // A recipe that did not ship with Omakai: its command runs only once it was agreed to.
    let (out, progress) = switch_agreeing(&m, "tiny-indexed", "touch model.gguf").await;
    assert_eq!(out.unwrap().context_tokens, 32768);
    assert_eq!(stages(&progress), vec!["download", "stop", "start", "check"]);
    assert!(progress[0].message.contains("2400 MiB"));
    assert!(dir.join("model.gguf").exists(), "the download command ran in the recipe directory");
    assert_eq!(
        w.stub.acts(),
        [
            format!("stop deployment {LONG}"),
            format!("deploy model --file {}", dir.join("deployment.yaml").display()),
            "start deployment tiny-indexed --wait".to_string(),
        ]
    );
    assert!(m.list().await.unwrap().iter().find(|r| r.name == "tiny-indexed").unwrap().downloaded);
}

#[tokio::test]
async fn missing_model_without_a_download_command_is_explained() {
    let w = world("http://127.0.0.1:1/v1");
    let dir = install_recipe("recipe-indexed", &w.dirs.user_recipes());
    std::fs::write(dir.join("omakai.toml"), "[download]\ncheck_path = \"model.gguf\"\n").unwrap();
    let m = w.manager().await;
    let (out, _) = switch(&m, "tiny-indexed").await;
    let err = format!("{:#}", out.unwrap_err());
    assert!(err.contains("not downloaded") && err.contains("model.gguf"), "{err}");

    std::fs::write(dir.join("omakai.toml"), "[download]\ncommand = \"echo boom >&2; exit 3\"\ncheck_path = \"model.gguf\"\n").unwrap();
    let (out, _) = switch_agreeing(&m, "tiny-indexed", "echo boom >&2; exit 3").await;
    let err = format!("{:#}", out.unwrap_err());
    assert!(err.contains("boom"), "{err}");
    assert_eq!(m.active().await.unwrap().recipe, LONG, "the running model was not touched");
}

#[tokio::test]
async fn stop_stops_our_deployments_only() {
    let w = world("http://127.0.0.1:1/v1");
    let m = w.manager().await;
    m.stop().await.unwrap();
    assert_eq!(w.stub.acts(), [format!("stop deployment {LONG}")]);
    assert_eq!(m.active().await, None);
}

#[tokio::test]
async fn stop_reports_a_model_that_is_still_loaded() {
    let mut w = world("http://127.0.0.1:1/v1");
    w.config.keystone.stop_timeout_secs = 0;
    w.stub.flag(&format!("stop-polls-{LONG}"), "100000");
    let m = w.manager().await;
    let err = format!("{:#}", m.stop().await.unwrap_err());
    assert!(err.contains(LONG) && err.contains("still `running`") && err.contains("may still hold the GPU"), "{err}");

    // A switch does not load the next model on top of one that would not go.
    let (out, progress) = switch(&m, FAST).await;
    assert!(format!("{:#}", out.unwrap_err()).contains("still `running`"));
    assert_eq!(stages(&progress), vec!["stop"]);
    assert!(w.stub.acts().iter().all(|l| l.starts_with("stop deployment")), "{:?}", w.stub.acts());
}

/// A recipe from elsewhere brings a command nobody here has read. Switching to it
/// runs that command only for someone who was shown exactly it and agreed; a switch
/// from anywhere that cannot ask (a picker, the bar, a wake) is refused with the way
/// to agree, and nothing is run or stopped.
#[tokio::test]
async fn a_download_command_that_did_not_ship_runs_only_when_agreed_to() {
    let fake = tool_caller().await;
    let w = world(&fake.url);
    let dir = install_recipe("recipe-indexed", &w.dirs.community_recipes());
    std::fs::write(dir.join("omakai.toml"), "[download]\ncommand = \"touch ran; touch model.gguf\"\ncheck_path = \"model.gguf\"\n").unwrap();
    let m = w.manager().await;

    let (out, progress) = switch(&m, "tiny-indexed").await;
    let err = format!("{:#}", out.unwrap_err());
    assert!(err.contains("did not ship with Omakai") && err.contains("`touch ran; touch model.gguf`"), "{err}");
    assert!(err.contains("omakai model use tiny-indexed") && err.contains("in a terminal"), "{err}");
    assert!(progress.is_empty() && !dir.join("ran").exists(), "nothing ran");
    assert!(w.stub.acts().is_empty(), "{:?}", w.stub.acts());
    assert_eq!(m.active().await.unwrap().recipe, LONG, "the running model was not touched");

    // Agreeing to some other command is not agreeing to this one.
    let (out, _) = switch_agreeing(&m, "tiny-indexed", "touch model.gguf").await;
    assert!(format!("{:#}", out.unwrap_err()).contains("did not ship with Omakai"));
    assert!(!dir.join("ran").exists());

    let (out, progress) = switch_agreeing(&m, "tiny-indexed", "touch ran; touch model.gguf").await;
    out.unwrap();
    assert_eq!(stages(&progress)[0], "download");
    assert!(dir.join("ran").exists());

    // Once the model is there, there is nothing left to agree to.
    let (out, _) = switch(&m, LONG).await;
    out.unwrap();
    let (out, _) = switch(&m, "tiny-indexed").await;
    out.unwrap();
}

/// A recipe from a repository usually names its model on Hugging Face, and Keystone
/// downloads it during the first start, which takes longer than a start is given.
#[tokio::test]
async fn a_start_that_runs_out_of_time_while_keystone_downloads_says_so() {
    let mut w = world("http://127.0.0.1:1/v1");
    w.config.keystone.start_timeout_secs = 1;
    let dir = w.dirs.community_recipes().join("fetched");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("deployment.yaml"), "name: fetched\nengine: llamacpp\nmodel: {hf: org/model@abc}\n").unwrap();
    w.stub.flag("start-sleeps-fetched", "4");
    let m = w.manager().await;
    assert!(m.list().await.unwrap().iter().any(|r| r.name == "fetched" && r.description == "Keystone downloads the model the first time it starts."));

    let (out, progress) = switch(&m, "fetched").await;
    let err = format!("{:#}", out.unwrap_err());
    assert!(err.contains("Keystone may still be downloading the model for fetched") && err.contains("Run `omakai model use fetched` again later"), "{err}");
    assert!(err.contains("did not finish within 1 s"), "{err}");
    assert!(progress.iter().any(|p| p.stage == "start" && p.message.contains("Keystone downloads the model first")), "{progress:?}");
}

/// A recipe Omakai ships was read by the people who ship it: asking for the model is
/// enough, as before.
#[tokio::test]
async fn a_shipped_recipe_downloads_when_its_model_is_asked_for() {
    let fake = tool_caller().await;
    let w = world(&fake.url);
    let dir = install_recipe("recipe-indexed", &w.dirs.share.join("recipes"));
    let m = w.manager().await;
    let (out, progress) = switch(&m, "tiny-indexed").await;
    out.unwrap();
    assert_eq!(stages(&progress)[0], "download");
    assert!(dir.join("model.gguf").exists());
}

/// A switch by someone who was shown what `agreed` names and agreed to it.
async fn switch_with(m: &Arc<dyn ModelManager>, recipe: &str, agreed: Agreement) -> (anyhow::Result<omakai_proto::ActiveModel>, Vec<SwitchProgress>) {
    let (tx, mut rx) = mpsc::channel(64);
    let out = m.use_recipe_allowing(recipe, &agreed, tx).await;
    let mut progress = vec![];
    while let Ok(p) = rx.try_recv() {
        progress.push(p);
    }
    (out, progress)
}

/// A recipe from elsewhere with a `manifest.yaml`: the engine it registers is a program
/// Keystone runs. It is registered only for someone who was shown exactly that engine and
/// agreed; without that, nothing is stopped or registered, and the way to agree is named.
#[tokio::test]
async fn a_custom_engine_that_did_not_ship_is_registered_only_when_agreed_to() {
    let fake = tool_caller().await;
    let w = world(&fake.url);
    let dir = install_recipe("recipe-fast", &w.dirs.community_recipes().join("custom"));
    std::fs::write(dir.join("deployment.yaml"), std::fs::read_to_string(dir.join("deployment.yaml")).unwrap().replace("name: inkling-2-mini-fast", "name: custom-fast")).unwrap();
    let m = w.manager().await;
    let recipe = omakai_model::Recipe::load(&dir, "community").unwrap();
    let engine = recipe.unread_engine().unwrap().unwrap();

    let (out, progress) = switch(&m, "custom-fast").await;
    let err = format!("{:#}", out.unwrap_err());
    assert!(err.contains("brings its own engine `llamacpp-inkling-fast`") && err.contains("/opt/llama.cpp/build/bin/llama-server"), "{err}");
    assert!(err.contains("omakai model use custom-fast") && err.contains("in a terminal"), "{err}");
    assert!(progress.is_empty() && w.stub.acts().is_empty(), "nothing stopped or registered: {:?}", w.stub.acts());
    assert_eq!(m.active().await.unwrap().recipe, LONG, "the running model was not touched");

    // An agreement to some other engine is not one to this engine.
    let (out, _) = switch_with(&m, "custom-fast", Agreement { download: None, engine: Some("0".repeat(64)) }).await;
    assert!(format!("{:#}", out.unwrap_err()).contains("brings its own engine"));

    // The manifest changed after the person read it: what they agreed to is not what would run.
    let manifest = std::fs::read_to_string(dir.join("manifest.yaml")).unwrap();
    std::fs::write(dir.join("manifest.yaml"), manifest.replace("--no-webui", "--webui")).unwrap();
    let (out, _) = switch_with(&m, "custom-fast", Agreement { download: None, engine: Some(engine.digest.clone()) }).await;
    assert!(format!("{:#}", out.unwrap_err()).contains("brings its own engine"));
    assert!(w.stub.acts().is_empty(), "{:?}", w.stub.acts());

    std::fs::write(dir.join("manifest.yaml"), &manifest).unwrap();
    let (out, _) = switch_with(&m, "custom-fast", Agreement { download: None, engine: Some(engine.digest.clone()) }).await;
    out.unwrap();
    assert!(
        w.stub.acts().iter().any(|a| a.starts_with("engine add --custom /opt/llama.cpp/build/bin/llama-server --name llamacpp-inkling-fast")),
        "{:?}",
        w.stub.acts()
    );
}

/// A recipe Omakai ships registers its engine on `model use`, as before.
#[tokio::test]
async fn a_shipped_custom_engine_is_registered_without_asking() {
    let fake = tool_caller().await;
    let w = world(&fake.url);
    let dir = install_recipe("recipe-fast", &w.dirs.share.join("recipes").join("custom"));
    std::fs::write(dir.join("deployment.yaml"), std::fs::read_to_string(dir.join("deployment.yaml")).unwrap().replace("name: inkling-2-mini-fast", "name: shipped-fast")).unwrap();
    let m = w.manager().await;
    assert_eq!(omakai_model::Recipe::load(&dir, "shipped").unwrap().unread_engine().unwrap(), None);
    let (out, _) = switch(&m, "shipped-fast").await;
    out.unwrap();
    assert!(w.stub.acts().iter().any(|a| a.starts_with("engine add --custom")), "{:?}", w.stub.acts());
}

#[tokio::test]
async fn legacy_capyctl_provider_name_still_resolves() {
    let fake = tool_caller().await;
    let w = world(&fake.url);
    std::fs::create_dir_all(&w.dirs.config).unwrap();
    std::fs::write(w.dirs.model_toml(), format!("provider = \"capyctl\"\nrecipe = \"{FAST}\"\n")).unwrap();
    assert_eq!(preferred_recipe(&w.config, &w.dirs), Some(format!("keystone:{FAST}")));

    let m = w.manager().await;
    let (out, _) = switch(&m, &format!("capyctl:{FAST}")).await;
    assert_eq!(out.unwrap().recipe, FAST);
}
