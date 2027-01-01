//! The three providers side by side: Keystone recipes, Omarchy's local models, endpoints.

mod common;

use common::{Fake, OmarchyStub, Resp, Stub, install_recipe, serve, text_chunk, tool_call_stream};
use omakai_core::config::EndpointEntry;
use omakai_core::{Config, ModelManager, SwitchProgress};
use omakai_model::omarchy::contract;
use omakai_model::{Dirs, Hardware, manager_with, preferred_recipe};
use std::sync::Arc;
use tokio::sync::mpsc;

const FAST: &str = "inkling-2-mini-fast";
const FOLD: &str = "qwen-coder-tensorfold";

struct World {
    tmp: tempfile::TempDir,
    ks: Stub,
    omarchy: OmarchyStub,
    dirs: Dirs,
    config: Config,
}

/// One Keystone recipe (`FAST`, serving at `ks_url`), one Omarchy text model (`FOLD`,
/// set up but stopped, serving at `omarchy_url` once started) next to an image model.
fn world(ks_url: &str, omarchy_url: &str) -> World {
    let tmp = tempfile::tempdir().unwrap();
    let dirs = Dirs { config: tmp.path().join("config"), data: tmp.path().join("data"), share: tmp.path().join("share"), cache: tmp.path().join("cache") };
    install_recipe("recipe-fast", &dirs.user_recipes());
    let ks = Stub::new();
    ks.set_deployments(&[(FAST, "running", 1, 32768)]);
    let omarchy = OmarchyStub::new();
    omarchy.set_models(&[(FOLD, "text", omarchy_url, 65536, "inactive", "dead"), ("pixel-painter", "image", "http://127.0.0.1:1/v1", 0, "active", "running")]);

    let mut config = Config::default();
    config.keystone.binary = ks.binary();
    config.keystone.base_url = ks_url.to_string();
    config.omarchy_models.binary = omarchy.binary();
    World { tmp, ks, omarchy, dirs, config }
}

impl World {
    async fn manager(&self) -> Arc<dyn ModelManager> {
        manager_with(&self.config, self.dirs.clone(), Hardware::default()).await.unwrap()
    }
    fn endpoint(&self, name: &str, url: &str) -> EndpointEntry {
        EndpointEntry { name: name.into(), base_url: url.into(), model: format!("{name}-model"), ..Default::default() }
    }
}

async fn switch(m: &Arc<dyn ModelManager>, name: &str) -> (anyhow::Result<omakai_proto::ActiveModel>, Vec<SwitchProgress>) {
    let (tx, mut rx) = mpsc::channel(64);
    let out = m.use_recipe(name, tx).await;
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

fn calls_the_tool() -> Resp {
    let chunks = tool_call_stream("ping", "{\"message\":\"ok\"}");
    Resp::sse(&chunks.iter().map(String::as_str).collect::<Vec<_>>())
}

fn only_talks() -> Resp {
    Resp::sse(&[&text_chunk("I would rather chat"), "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n", "data: [DONE]\n\n"])
}

async fn tool_caller() -> Fake {
    serve(vec![calls_the_tool()]).await
}

/// An Omarchy model server: `GET /models` first, then chat.
async fn omarchy_server(chat: Resp) -> Fake {
    serve(vec![Resp::json(200, r#"{"object":"list","data":[{"id":"served-by-tensorfold"}]}"#), chat]).await
}

const DEAD: &str = "http://127.0.0.1:1/v1";

// ---- the Omarchy contract ----

#[test]
fn omarchy_status_lists_text_models_that_are_set_up() {
    let json = r#"{"models":{
        "zeta":{"recipe":"zeta","name":"Zeta 9","vendor":"acme","unit":"active","sub_state":"running","endpoint":"http://127.0.0.1:11435/v1","ctx":131072,"kind":"text"},
        "alpha":{"recipe":"alpha","unit":"inactive","sub_state":"dead"},
        "painter":{"recipe":"painter","unit":"active","sub_state":"running","kind":"image"},
        "tune":{"recipe":"tune","unit":"inactive","kind":"music"},
        "clip":{"recipe":"clip","unit":"inactive","kind":"video"},
        "coming":{"recipe":"coming","unit":"installing","kind":"text"},
        "going":{"recipe":"going","unit":"removing","kind":"text"},
        "broken":{"recipe":"broken","unit":"failed","error":"out of memory","kind":"text"}
    },"last":"zeta","ram_total_gib":125.1,"best":"zeta"}"#;
    let models = contract::parse_status(json).unwrap();
    assert_eq!(models.iter().map(|m| m.recipe.as_str()).collect::<Vec<_>>(), ["alpha", "broken", "zeta"]);
    let (alpha, broken, zeta) = (&models[0], &models[1], &models[2]);
    assert_eq!((zeta.name.as_str(), zeta.endpoint.as_deref(), zeta.context_tokens), ("Zeta 9", Some("http://127.0.0.1:11435/v1"), Some(131072)));
    assert!(zeta.ready() && zeta.holds_memory());
    assert_eq!((alpha.name.as_str(), alpha.endpoint.as_deref()), ("alpha", None), "a model without `kind` is a text model, named by its recipe");
    assert!(!alpha.ready() && !alpha.holds_memory());
    assert!(!broken.holds_memory() && broken.error == "out of memory");

    for (unit, sub, ready, holds) in [("activating", "start", false, true), ("deactivating", "stop", false, true), ("active", "", true, true)] {
        let json = format!(r#"{{"models":{{"m":{{"recipe":"m","unit":"{unit}","sub_state":"{sub}"}}}}}}"#);
        let m = &contract::parse_status(&json).unwrap()[0];
        assert_eq!((m.ready(), m.holds_memory()), (ready, holds), "{unit}/{sub}");
    }
    for bad in ["", "{", "[]", "null", r#"{"models":[]}"#] {
        assert_eq!(contract::parse_status(bad), None, "{bad}");
    }
    assert_eq!(contract::parse_status(r#"{"models":{}}"#), Some(vec![]));
}

#[test]
fn omarchy_list_and_served_model_are_read_leniently() {
    let rows = contract::parse_list(
        r#"[{"id":"zeta","kind":"text","name":"Zeta","runtime":"tensorfold","context":131072,"decode_tok_s":41.5,"memory_gib":18.5,"memory_kind":"gpu","download_gib":2,"installed":true,"available":true},
            {"id":"old","kind":"text","retired":true},{"id":"pic","kind":"image"},{"name":"no id"},
            {"id":"bare"},{"id":"no","available":false,"reason":""}]"#,
    );
    assert_eq!(rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["zeta", "bare", "no"]);
    let zeta = &rows[0];
    assert_eq!((zeta.context_tokens, zeta.tokens_per_second, zeta.gpu_mib, zeta.ram_mib, zeta.download_mib), (Some(131072), Some(41.5), Some(18944), None, Some(2048)));
    assert!(zeta.installed && zeta.unfit_reason.is_none() && zeta.runtime == "tensorfold");
    assert_eq!((rows[1].name.as_str(), rows[1].installed, rows[1].unfit_reason.clone()), ("bare", false, None));
    assert!(rows[2].unfit_reason.is_some());
    assert!(contract::parse_list(r#"{"recipes":[]}"#).is_empty() && contract::parse_list("nope").is_empty());

    assert_eq!(contract::parse_served_model(r#"{"data":[{"id":"a"},{"id":"b"}]}"#).as_deref(), Some("a"));
    for bad in ["", "{}", r#"{"data":[]}"#, r#"{"data":[{"id":""}]}"#] {
        assert_eq!(contract::parse_served_model(bad), None, "{bad}");
    }
}

#[test]
fn real_omarchy_output_parses() {
    let list = std::fs::read_to_string(format!("{}/omarchy-models-list.json", common::FIXTURES)).unwrap();
    let rows = contract::parse_list(&list);
    assert_eq!(rows.len(), 11, "the text recipes of the 23");
    assert!(rows.iter().all(|r| !r.installed));
    let fits: Vec<&str> = rows.iter().filter(|r| r.unfit_reason.is_none()).map(|r| r.id.as_str()).collect();
    assert_eq!(fits, ["inkling-2-mini-llamacpp"]);
    let llama = rows.iter().find(|r| r.id == "inkling-2-mini-llamacpp").unwrap();
    assert_eq!((llama.name.as_str(), llama.runtime.as_str(), llama.context_tokens, llama.ram_mib, llama.gpu_mib), ("Inkling 2 Mini", "llamacpp-inkling2", Some(262144), Some(29696), None));
    let fold = rows.iter().find(|r| r.id == "qwen3.8-27b-tensorfold").unwrap();
    assert!(fold.runtime == "tensorfold" && fold.unfit_reason.as_deref().unwrap().contains("can't run on"), "{fold:?}");

    let status = std::fs::read_to_string(format!("{}/omarchy-models-status-empty.json", common::FIXTURES)).unwrap();
    assert_eq!(contract::parse_status(&status), Some(vec![]));
}

#[tokio::test]
async fn the_real_catalog_is_listed_with_engines_and_what_does_not_fit() {
    let w = world(DEAD, DEAD);
    w.omarchy.set_models(&[]);
    w.omarchy.flag("list.json", &std::fs::read_to_string(format!("{}/omarchy-models-list.json", common::FIXTURES)).unwrap());
    let m = w.manager().await;
    let list: Vec<_> = m.list().await.unwrap().into_iter().filter(|r| r.provider == "omarchy").collect();
    assert_eq!(list.len(), 11);
    assert!(list.windows(2).all(|p| p[0].name < p[1].name), "sorted by name");
    let llama = list.iter().find(|r| r.name == "inkling-2-mini-llamacpp").unwrap();
    assert!(!llama.downloaded && llama.unfit_reason.is_none() && llama.description.contains("llamacpp-inkling2 engine"), "{llama:?}");
    let fold = list.iter().find(|r| r.name == "inkling-2-mini-tensorfold").unwrap();
    assert!(fold.description.contains("tensorfold-inkling2 engine") && fold.unfit_reason.as_deref().unwrap().contains("can't run on"), "{fold:?}");

    // One that cannot run here is refused before anything is stopped.
    let err = format!("{:#}", switch(&m, "inkling-2-mini-tensorfold").await.0.unwrap_err());
    assert!(err.contains("does not fit this machine") && err.contains("can't run on"), "{err}");
    assert!(w.ks.acts().is_empty() && w.omarchy.acts().is_empty());
}

#[tokio::test]
async fn a_model_that_is_not_set_up_is_set_up_by_omarchy_with_its_progress_passed_on() {
    let fake = omarchy_server(calls_the_tool()).await;
    let w = world(DEAD, DEAD);
    w.omarchy.flag("list.json", r#"[{"id":"fresh-gufo","kind":"text","name":"Fresh","runtime":"gufo","installed":false,"available":true,"download_gib":4.5}]"#);
    w.omarchy.flag("use-endpoint", &fake.url);
    let m = w.manager().await;
    let fresh = m.list().await.unwrap().into_iter().find(|r| r.name == "fresh-gufo").unwrap();
    assert_eq!((fresh.downloaded, fresh.download_mib), (false, Some(4608)));

    let (out, progress) = switch(&m, "fresh-gufo").await;
    assert_eq!(out.unwrap().recipe, "fresh-gufo");
    assert_eq!(stages(&progress), vec!["stop", "download", "check"]);
    let said: Vec<&str> = progress.iter().filter(|p| p.stage == "download").map(|p| p.message.as_str()).collect();
    assert!(said[0].contains("omarchy models use fresh-gufo") && said.contains(&"Pulling the runtime image"), "{said:?}");
    assert_eq!(w.omarchy.acts(), ["use fresh-gufo"]);
    assert!(m.list().await.unwrap().iter().any(|r| r.name == "fresh-gufo" && r.active && r.downloaded));

    // A setup that fails says what Omarchy said, and the previous model comes back.
    w.omarchy.flag("list.json", r#"[{"id":"other-gufo","kind":"text"}]"#);
    w.omarchy.flag("use-fails-other-gufo", "");
    let err = format!("{:#}", switch(&m, "other-gufo").await.0.unwrap_err());
    assert!(err.contains("Couldn't install podman crun") && err.contains("in a terminal") && err.contains("Went back to fresh-gufo"), "{err}");
}

// ---- listing ----

#[tokio::test]
async fn all_three_providers_are_listed_side_by_side() {
    let mut w = world(DEAD, DEAD);
    w.omarchy.flag("list.json", r#"[{"id":"qwen-coder-tensorfold","runtime":"tensorfold","context":65536,"decode_tok_s":52.0,"memory_gib":20.0,"memory_kind":"gpu"}]"#);
    w.config.model.endpoints = vec![w.endpoint("desk", "http://127.0.0.1:8080/v1"), w.endpoint("big", "https://api.example.invalid/v1")];
    let m = w.manager().await;
    let list = m.list().await.unwrap();

    let got: Vec<_> = list.iter().map(|r| (r.name.as_str(), r.provider.as_str(), r.active)).collect();
    assert_eq!(got, [(FAST, "keystone", true), (FOLD, "omarchy", false), ("big", "endpoint", false), ("desk", "endpoint", false)]);
    let fold = &list[1];
    assert_eq!((fold.context_tokens, fold.tokens_per_second, fold.gpu_mib, fold.downloaded), (Some(65536), Some(52.0), Some(20480), true));
    assert!(fold.description.contains("tensorfold engine") && fold.description.contains("Omarchy"), "{}", fold.description);
    assert!(list[2].description.contains("off this machine") && list[3].description.contains("OpenAI-compatible"), "{list:?}");
    assert!(!list.iter().any(|r| r.name == "pixel-painter"), "image models are not Omakai's to run");
    // Listing starts and stops nothing.
    assert!(w.omarchy.acts().is_empty() && w.ks.acts().is_empty());
}

#[tokio::test]
async fn a_machine_without_omarchy_models_just_lists_the_rest() {
    let mut w = world(DEAD, DEAD);
    w.config.omarchy_models.binary = w.tmp.path().join("missing/omarchy-models").to_string_lossy().to_string();
    let m = w.manager().await;
    assert_eq!(m.list().await.unwrap().iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), [FAST]);
    m.stop().await.unwrap();

    // Nor does a broken one get in the way.
    let broken = w.tmp.path().join("omarchy-models");
    omakai_testkit::write_executable(&broken, "#!/bin/bash\necho 'Error: no engine' >&2\nexit 1\n");
    w.config.omarchy_models.binary = broken.to_string_lossy().to_string();
    let m = w.manager().await;
    assert_eq!(m.list().await.unwrap().len(), 1);

    w.config.omarchy_models.binary = w.omarchy.binary();
    w.config.omarchy_models.enabled = false;
    assert_eq!(w.manager().await.list().await.unwrap().len(), 1);
    assert!(w.omarchy.log().is_empty(), "turned off means not even asked");
}

#[tokio::test]
async fn nothing_external_exists_by_default() {
    let w = world(DEAD, DEAD);
    assert!(w.manager().await.list().await.unwrap().iter().all(|r| r.provider != "endpoint"));
}

// ---- switching across providers ----

#[tokio::test]
async fn switching_to_an_omarchy_model_stops_the_keystone_one_first() {
    let fake = omarchy_server(calls_the_tool()).await;
    let w = world(DEAD, &fake.url);
    let m = w.manager().await;
    assert_eq!(m.active().await.unwrap().recipe, FAST);

    let (out, progress) = switch(&m, FOLD).await;
    let active = out.unwrap();
    assert_eq!((active.recipe.as_str(), active.model.as_str(), active.context_tokens, active.location.as_str()), (FOLD, "served-by-tensorfold", 65536, "local"));
    assert_eq!(stages(&progress), vec!["stop", "start", "check"]);
    assert_eq!(w.ks.acts(), [format!("stop deployment {FAST}")]);
    assert_eq!(w.omarchy.acts(), [format!("start {FOLD}")]);

    // The check went to Omarchy's endpoint, with the name the server gave and no key.
    let body: serde_json::Value = serde_json::from_str(&fake.requests.lock().unwrap()[1]).unwrap();
    assert_eq!(body["model"], "served-by-tensorfold");
    assert!(!fake.headers.lock().unwrap()[1].contains("authorization"));

    let recorded = std::fs::read_to_string(w.dirs.model_toml()).unwrap();
    assert!(recorded.contains("provider = \"omarchy\"") && recorded.contains(&format!("recipe = \"{FOLD}\"")), "{recorded}");
    assert_eq!(preferred_recipe(&w.config, &w.dirs), Some(format!("omarchy:{FOLD}")));
    let list = m.list().await.unwrap();
    assert_eq!(list.iter().filter(|r| r.active).map(|r| r.name.as_str()).collect::<Vec<_>>(), [FOLD]);

    // A daemon that restarts finds the Omarchy model still up and adopts it, starting nothing.
    let fake2 = omarchy_server(calls_the_tool()).await;
    w.omarchy.set_models(&[(FOLD, "text", &fake2.url, 65536, "inactive", "dead")]);
    let again = w.manager().await;
    assert_eq!(again.active().await.unwrap().recipe, FOLD);
    assert_eq!(w.omarchy.acts(), [format!("start {FOLD}")]);

    // And back: the Omarchy model is stopped (and seen stopped) before Keystone loads its own.
    let ks_fake = tool_caller().await;
    let mut w2 = World { config: w.config.clone(), ..w };
    w2.config.keystone.base_url = ks_fake.url.clone();
    let m = w2.manager().await;
    let (out, progress) = switch(&m, &format!("keystone:{FAST}")).await;
    assert_eq!(out.unwrap().recipe, FAST);
    assert_eq!(stages(&progress), vec!["stop", "start", "check"]);
    assert_eq!(w2.omarchy.acts(), [format!("start {FOLD}"), format!("stop {FOLD}")]);
    assert_eq!(w2.ks.acts(), [format!("stop deployment {FAST}"), format!("start deployment {FAST} --wait")]);
}

#[tokio::test]
async fn a_failed_check_goes_back_to_the_model_of_the_other_provider() {
    let fake = omarchy_server(only_talks()).await;
    let w = world(DEAD, &fake.url);
    let m = w.manager().await;
    let (out, progress) = switch(&m, FOLD).await;
    let err = format!("{:#}", out.unwrap_err());
    assert!(err.contains("tool-call check") && err.contains(&format!("Went back to {FAST}")), "{err}");
    assert_eq!(stages(&progress), vec!["stop", "start", "check", "rollback"]);
    assert_eq!(w.omarchy.acts(), [format!("start {FOLD}"), format!("stop {FOLD}")]);
    assert_eq!(w.ks.acts(), [format!("stop deployment {FAST}"), format!("start deployment {FAST} --wait")]);
    assert_eq!(m.active().await.unwrap().recipe, FAST);
    assert!(!w.dirs.model_toml().exists(), "a failed switch is not recorded");
}

#[tokio::test]
async fn an_omarchy_model_that_fails_to_start_goes_back_too() {
    let w = world(DEAD, DEAD);
    w.omarchy.flag(&format!("start-fails-{FOLD}"), "");
    let m = w.manager().await;
    let (out, _) = switch(&m, FOLD).await;
    let err = format!("{:#}", out.unwrap_err());
    assert!(err.contains("could not load") && err.contains(&format!("Went back to {FAST}")), "{err}");
    assert_eq!(m.active().await.unwrap().recipe, FAST);
}

#[tokio::test]
async fn an_omarchy_model_that_will_not_stop_blocks_the_switch_and_says_so() {
    let ks_fake = tool_caller().await;
    let mut w = world(&ks_fake.url, DEAD);
    w.ks.set_deployments(&[(FAST, "stopped", 0, 32768)]);
    w.omarchy.set_models(&[(FOLD, "text", DEAD, 65536, "active", "running")]);
    w.omarchy.flag(&format!("stop-lingers-{FOLD}"), "");
    w.config.omarchy_models.stop_timeout_secs = 0;
    let m = w.manager().await;
    let (out, _) = switch(&m, FAST).await;
    let err = format!("{:#}", out.unwrap_err());
    assert!(err.contains(FOLD) && err.contains("still `active`") && err.contains("may still hold the GPU"), "{err}");
    assert!(w.ks.acts().is_empty(), "Keystone was not asked to load on top of it");
    assert!(format!("{:#}", m.stop().await.unwrap_err()).contains("may not be stopped"));
}

// ---- endpoints ----

#[tokio::test]
async fn switching_to_an_endpoint_checks_it_then_frees_the_gpu() {
    let fake = tool_caller().await;
    let key = "sk-from-the-key-file";
    let mut w = world(DEAD, DEAD);
    let key_file = w.tmp.path().join("desk.key");
    std::fs::write(&key_file, format!("{key}\n")).unwrap();
    w.config.model.endpoints = vec![EndpointEntry { api_key_file: Some(key_file), context_tokens: 8192, ..w.endpoint("desk", &fake.url) }];
    let m = w.manager().await;

    let (out, progress) = switch(&m, "desk").await;
    let active = out.unwrap();
    assert_eq!((active.recipe.as_str(), active.model.as_str(), active.context_tokens, active.location.as_str()), ("desk", "desk-model", 8192, "local"));
    assert_eq!(stages(&progress), vec!["check", "stop"]);
    let stop = &progress.last().unwrap().message;
    assert!(stop.contains(FAST) && stop.contains("free the GPU") && stop.contains("desk"), "{stop}");
    assert_eq!(w.ks.acts(), [format!("stop deployment {FAST}")]);

    let body: serde_json::Value = serde_json::from_str(&fake.requests.lock().unwrap()[0]).unwrap();
    assert_eq!(body["model"], "desk-model");
    assert!(fake.headers.lock().unwrap()[0].contains(&format!("authorization: bearer {key}")));

    // The key is nowhere but the key file: not in listings, not in what Omakai writes.
    let listed = serde_json::to_string(&m.list().await.unwrap()).unwrap();
    let recorded = std::fs::read_to_string(w.dirs.model_toml()).unwrap();
    assert!(!listed.contains(key) && !recorded.contains(key));
    assert!(recorded.contains("provider = \"endpoint\"") && recorded.contains("recipe = \"desk\""), "{recorded}");

    // After a restart the endpoint is in use again, with nothing started or stopped.
    let before = (w.ks.acts(), w.omarchy.acts());
    let again = w.manager().await;
    assert_eq!(again.active().await.unwrap().recipe, "desk");
    assert!(again.client().await.is_ok());
    assert_eq!((w.ks.acts(), w.omarchy.acts()), before);

    // `stop` is honoured until a model is chosen again.
    again.stop().await.unwrap();
    assert_eq!(again.active().await, None);
    assert!(format!("{:#}", again.client().await.err().unwrap()).contains("No model is running"));
}

#[tokio::test]
async fn an_endpoint_that_fails_its_check_leaves_the_local_model_alone() {
    let fake = serve(vec![only_talks()]).await;
    let mut w = world(DEAD, DEAD);
    w.config.model.endpoints = vec![w.endpoint("desk", &fake.url)];
    let m = w.manager().await;
    let (out, progress) = switch(&m, "desk").await;
    let err = format!("{:#}", out.unwrap_err());
    assert!(err.contains("tool-call check") && err.contains(&format!("{FAST} is still in use")), "{err}");
    assert_eq!(stages(&progress), vec!["check"]);
    assert!(w.ks.acts().is_empty());
    assert_eq!(m.active().await.unwrap().recipe, FAST);
}

#[tokio::test]
async fn switching_from_an_endpoint_back_to_a_local_model_and_rolling_back_to_it() {
    let endpoint = tool_caller().await;
    let silent = serve(vec![only_talks()]).await;
    let mut w = world(&silent.url, DEAD);
    w.ks.set_deployments(&[(FAST, "stopped", 0, 32768)]);
    w.config.model.endpoints = vec![w.endpoint("desk", &endpoint.url)];
    let m = w.manager().await;
    assert_eq!(switch(&m, "endpoint:desk").await.0.unwrap().recipe, "desk");

    // The local recipe fails its check: Omakai goes back to the endpoint.
    let (out, progress) = switch(&m, FAST).await;
    let err = format!("{:#}", out.unwrap_err());
    assert!(err.contains("Went back to desk"), "{err}");
    assert_eq!(stages(&progress), vec!["start", "check", "rollback"]);
    assert_eq!(w.ks.acts(), [format!("start deployment {FAST} --wait"), format!("stop deployment {FAST}")]);
    assert_eq!(m.active().await.unwrap().recipe, "desk");
}

#[tokio::test]
async fn a_name_two_providers_share_is_qualified_in_both() {
    let fake = tool_caller().await;
    let mut w = world(DEAD, DEAD);
    w.config.model.endpoints = vec![w.endpoint(FAST, &fake.url)];
    let m = w.manager().await;
    let list = m.list().await.unwrap();
    let names: Vec<_> = list.iter().map(|r| (r.name.clone(), r.active)).collect();
    assert_eq!(names, [(format!("keystone:{FAST}"), true), (FOLD.to_string(), false), (format!("endpoint:{FAST}"), false)]);
    assert_eq!(m.active().await.unwrap().recipe, format!("keystone:{FAST}"));

    let err = format!("{:#}", switch(&m, FAST).await.0.unwrap_err());
    assert!(err.contains("More than one") && err.contains(&format!("keystone:{FAST}")) && err.contains(&format!("endpoint:{FAST}")), "{err}");

    let active = switch(&m, &format!("endpoint:{FAST}")).await.0.unwrap();
    assert_eq!((active.recipe.as_str(), active.model.as_str()), (format!("endpoint:{FAST}").as_str(), format!("{FAST}-model").as_str()));
    // The qualified form is always accepted, shared name or not.
    let err = format!("{:#}", switch(&m, &format!("omarchy:{FAST}")).await.0.unwrap_err());
    assert!(err.contains("There is no model named"), "{err}");
    let err = format!("{:#}", switch(&m, "nope").await.0.unwrap_err());
    assert!(err.contains(&format!("keystone:{FAST}")) && err.contains(FOLD), "{err}");
}

#[tokio::test]
async fn endpoints_are_added_and_removed_and_kept_in_endpoints_toml() {
    let fake = tool_caller().await;
    let w = world(DEAD, DEAD);
    let m = w.manager().await;
    let file = w.dirs.config.join("endpoints.toml");

    m.add_endpoint(EndpointEntry { api_key_env: "OMAKAI_TEST_NO_SUCH_KEY".into(), context_tokens: 128000, ..w.endpoint("big", &fake.url) }).await.unwrap();
    m.add_endpoint(w.endpoint("desk", "http://127.0.0.1:8080/v1")).await.unwrap();
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.contains("[[endpoints]]") && text.contains("name = \"big\"") && text.contains("api_key_env = \"OMAKAI_TEST_NO_SUCH_KEY\""), "{text}");
    let list = m.list().await.unwrap();
    let big = list.iter().find(|r| r.name == "big").unwrap();
    assert_eq!((big.provider.as_str(), big.context_tokens), ("endpoint", Some(128000)));

    // A new manager (a restarted daemon) reads them back, and they can be used.
    let m = w.manager().await;
    assert_eq!(switch(&m, "big").await.0.unwrap().context_tokens, 128000);

    for (entry, needle) in [
        (w.endpoint("big", &fake.url), "already exists"),
        (w.endpoint("../evil", &fake.url), "cannot be used as an endpoint name"),
        (w.endpoint("ftp", "ftp://example.invalid"), "is not a URL"),
        (EndpointEntry { model: " ".into(), ..w.endpoint("m", &fake.url) }, "--model"),
        (EndpointEntry { api_key_env: "A".into(), api_key_file: Some("/k".into()), ..w.endpoint("k", &fake.url) }, "not both"),
    ] {
        let err = format!("{:#}", m.add_endpoint(entry).await.unwrap_err());
        assert!(err.contains(needle), "{needle}: {err}");
    }

    // Removing the one in use leaves no model active; the qualified name works too.
    m.remove_endpoint("endpoint:big").await.unwrap();
    assert_eq!(m.active().await, None);
    assert!(!std::fs::read_to_string(&file).unwrap().contains("big"));
    m.remove_endpoint("desk").await.unwrap();
    assert!(format!("{:#}", m.remove_endpoint("desk").await.unwrap_err()).contains("There is no endpoint named"));
    assert!(m.list().await.unwrap().iter().all(|r| r.provider != "endpoint"));
}

#[tokio::test]
async fn an_endpoint_in_config_toml_is_removed_there() {
    let mut w = world(DEAD, DEAD);
    w.config.model.endpoints = vec![w.endpoint("desk", "http://127.0.0.1:8080/v1")];
    let m = w.manager().await;
    assert!(format!("{:#}", m.remove_endpoint("desk").await.unwrap_err()).contains("config.toml"));
    assert!(format!("{:#}", m.add_endpoint(w.endpoint("desk", "http://127.0.0.1:1/v1")).await.unwrap_err()).contains("already exists"));
}

#[tokio::test]
async fn a_missing_key_file_is_explained_when_the_model_is_used() {
    let fake = tool_caller().await;
    let mut w = world(DEAD, DEAD);
    let missing = w.tmp.path().join("nope.key");
    w.config.model.endpoints = vec![EndpointEntry { api_key_file: Some(missing), ..w.endpoint("desk", &fake.url) }];
    let m = w.manager().await;
    let err = format!("{:#}", switch(&m, "desk").await.0.unwrap_err());
    assert!(err.contains("cannot read the API key file") && err.contains("nope.key"), "{err}");
    assert_eq!(m.active().await.unwrap().recipe, FAST, "the local model was not touched");
}

// ---- configs written before providers ran side by side ----

#[tokio::test]
async fn the_old_single_endpoint_config_still_gives_that_model() {
    let fake = tool_caller().await;
    let mut w = world(DEAD, DEAD);
    w.ks.set_deployments(&[(FAST, "stopped", 0, 32768)]);
    w.config.model.provider = "endpoint".into();
    w.config.model.endpoint.base_url = fake.url.clone();
    w.config.model.endpoint.model = "my-model".into();
    w.config.model.endpoint.context_tokens = 8192;
    assert_eq!(preferred_recipe(&w.config, &w.dirs).as_deref(), Some("endpoint:my-model"));
    let m = w.manager().await;

    let active = m.active().await.unwrap();
    assert_eq!((active.recipe.as_str(), active.model.as_str(), active.context_tokens, active.location.as_str()), ("my-model", "my-model", 8192, "local"));
    let list = m.list().await.unwrap();
    assert!(list.iter().any(|r| r.name == "my-model" && r.active && r.provider == "endpoint"));
    // It is one model among the others now, not the only one.
    assert!(list.iter().any(|r| r.name == FAST) && list.iter().any(|r| r.name == FOLD));

    let (tx, _rx) = mpsc::channel(8);
    let req = omakai_core::ChatRequest {
        messages: vec![omakai_core::Message::user("x")],
        ..Default::default()
    };
    let out = m.client().await.unwrap().chat(req, tx, omakai_core::CancellationToken::new()).await.unwrap();
    assert_eq!(out.message.tool_calls[0].name, "ping");
    // The last request: the first was the manager asking whether the server is there.
    let body: serde_json::Value = serde_json::from_str(fake.requests.lock().unwrap().last().unwrap()).unwrap();
    assert_eq!(body["model"], "my-model");
}

#[tokio::test]
async fn an_endpoint_whose_server_is_off_is_not_the_running_model() {
    // The machine was restarted, and the server behind the chosen endpoint was not.
    let mut w = world(DEAD, DEAD);
    w.ks.set_deployments(&[(FAST, "stopped", 0, 32768)]);
    w.config.model.provider = "endpoint".into();
    w.config.model.endpoint.base_url = DEAD.into();
    w.config.model.endpoint.model = "my-model".into();
    let m = w.manager().await;
    // Nothing is running, and the status says so, instead of "ready" until the first
    // message fails.
    assert_eq!(m.active().await, None);
    // With a local model up, that one is used instead of a server that is not there.
    w.ks.set_deployments(&[(FAST, "running", 1, 32768)]);
    assert_eq!(w.manager().await.active().await.unwrap().recipe, FAST);
    w.ks.set_deployments(&[(FAST, "stopped", 0, 32768)]);
    let list = m.list().await.unwrap();
    assert!(list.iter().any(|r| r.name == "my-model" && !r.active), "it is still on offer, just not running");
    let why = m.client().await.err().expect("no client for a model that is not there").to_string();
    assert!(why.contains("No model is running"), "{why}");
}

#[tokio::test]
async fn the_old_cloud_section_is_listed_only_when_enabled() {
    // The address is one that answers: a cloud model whose server cannot be reached is
    // not the running model.
    let fake = tool_caller().await;
    let mut w = world(DEAD, DEAD);
    w.config.model.provider = "cloud".into();
    w.config.cloud.base_url = fake.url.clone();
    w.config.cloud.model = "big".into();
    // Not enabled: the daemon still starts, the local model is in use, nothing leaves the machine.
    let m = w.manager().await;
    assert!(!m.list().await.unwrap().iter().any(|r| r.name == "big"));
    assert_eq!(m.active().await.unwrap().location, "local");
    assert!(format!("{:#}", switch(&m, "big").await.0.unwrap_err()).contains("There is no model named"));

    w.config.cloud.enabled = true;
    let m = w.manager().await;
    let active = m.active().await.unwrap();
    assert_eq!((active.model.as_str(), active.location.as_str(), active.context_tokens), ("big", "cloud", 128000));

    // An unknown provider value from an old file no longer stops the daemon.
    w.config.model.provider = "ollama".into();
    assert_eq!(w.manager().await.active().await.unwrap().recipe, FAST);
}

#[tokio::test]
async fn endpoint_fallbacks_enforce_cross_origin_consent_strict_keys_and_keep_active_when_primary_down() {
    let backup = serve(vec![
        calls_the_tool(),
        Resp::json(200, r#"{"object":"list","data":[{"id":"backup-model"}]}"#),
        calls_the_tool(),
    ])
    .await;

    // 1. Cross-origin fallback (different port) without `allow_cross_origin_fallback = true` is refused.
    let mut w = world(DEAD, DEAD);
    w.ks.set_deployments(&[(FAST, "stopped", 0, 32768)]);
    let mut primary = w.endpoint("primary", DEAD);
    primary.context_tokens = 32768;
    primary.fallbacks = vec!["backup".into()];
    let mut backup_entry = w.endpoint("backup", &backup.url);
    backup_entry.context_tokens = 32768;
    w.config.model.endpoints = vec![primary.clone(), backup_entry.clone()];

    let m = w.manager().await;
    let listed = m.list().await.unwrap();
    let row = listed.iter().find(|r| r.name == "primary").unwrap();
    assert!(
        row.needs_setup.as_deref().unwrap().contains("allow_cross_origin_fallback = true"),
        "{row:?}"
    );
    let err = format!("{:#}", switch(&m, "primary").await.0.unwrap_err());
    assert!(err.contains("allow_cross_origin_fallback = true"), "{err}");

    // 2. With opt-in, a missing key on a fallback leg fails closed (never sends an unauthenticated request).
    primary.allow_cross_origin_fallback = true;
    backup_entry.api_key_env = "OMAKAI_TEST_MISSING_FALLBACK_KEY_A2".into();
    w.config.model.endpoints = vec![primary.clone(), backup_entry.clone()];
    let m = w.manager().await;
    let err = format!("{:#}", switch(&m, "primary").await.0.unwrap_err());
    assert!(err.contains("OMAKAI_TEST_MISSING_FALLBACK_KEY_A2"), "{err}");

    // 3. With valid key files, an unreachable primary stays active via its answering fallback and sends the fallback's key + model.
    let p_key = w.tmp.path().join("primary.key");
    let b_key = w.tmp.path().join("backup.key");
    std::fs::write(&p_key, "sk-primary\n").unwrap();
    std::fs::write(&b_key, "sk-backup\n").unwrap();
    primary.api_key_file = Some(p_key);
    primary.first_token_timeout_secs = Some(2);
    backup_entry.api_key_env.clear();
    backup_entry.api_key_file = Some(b_key);
    w.config.model.endpoints = vec![primary, backup_entry];

    let m = w.manager().await;
    let active = switch(&m, "primary").await.0.unwrap();
    assert_eq!(active.recipe, "primary");

    // Restarted daemon probes `/models` on primary (DEAD), falls back to backup's `/models`, and adopts `primary`.
    let again = w.manager().await;
    assert_eq!(again.active().await.unwrap().recipe, "primary");

    let (tx, _rx) = mpsc::channel(8);
    let req = omakai_core::ChatRequest {
        messages: vec![omakai_core::Message::user("hello")],
        max_tokens: Some(64),
        ..Default::default()
    };
    let out = again.client().await.unwrap().chat(req, tx, omakai_core::CancellationToken::new()).await.unwrap();
    assert_eq!(out.message.tool_calls[0].name, "ping");
    let last_head = backup.headers.lock().unwrap().last().unwrap().clone();
    let last_body: serde_json::Value = serde_json::from_str(backup.requests.lock().unwrap().last().unwrap()).unwrap();
    assert!(last_head.contains("authorization: bearer sk-backup"), "{last_head}");
    assert_eq!(last_body["model"], "backup-model");
    let notice = again.health_notice().unwrap();
    assert!(notice.contains("serving via fallback `backup`"), "{notice}");

    // 4. A healthy primary still starts and serves when a configured fallback key or fallback endpoint is missing!
    let healthy_primary_srv = serve(vec![calls_the_tool(), calls_the_tool()]).await;
    let unused_fb_srv = serve(vec![calls_the_tool()]).await;
    let mut w_graceful = world(DEAD, DEAD);
    w_graceful.ks.set_deployments(&[(FAST, "stopped", 0, 32768)]);
    let mut hp = w_graceful.endpoint("healthy-primary", &healthy_primary_srv.url);
    hp.fallbacks = vec!["unconfigured-fb".into(), "nonexistent-fb".into()];
    hp.allow_cross_origin_fallback = true;
    let mut unconf_fb = w_graceful.endpoint("unconfigured-fb", &unused_fb_srv.url);
    unconf_fb.api_key_env = "OMAKAI_TEST_MISSING_FALLBACK_KEY_A2".into();
    w_graceful.config.model.endpoints = vec![hp, unconf_fb];

    let m_graceful = w_graceful.manager().await;
    let active = switch(&m_graceful, "healthy-primary").await.0.unwrap();
    assert_eq!(active.recipe, "healthy-primary");
    let (tx, _rx) = mpsc::channel(8);
    let out = m_graceful
        .client()
        .await
        .unwrap()
        .chat(
            omakai_core::ChatRequest {
                messages: vec![omakai_core::Message::user("hi")],
                ..Default::default()
            },
            tx,
            omakai_core::CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(out.message.tool_calls[0].name, "ping");
    assert!(
        unused_fb_srv.requests.lock().unwrap().is_empty(),
        "fallback with missing key must never receive an unauthenticated request"
    );
    let skipped_notice = m_graceful.health_notice().unwrap();
    assert!(skipped_notice.contains("unconfigured-fb") && skipped_notice.contains("nonexistent-fb"), "{skipped_notice}");

    // 5. Removing an endpoint listed in another endpoint's `fallbacks` is refused naming the dependent endpoint.
    let w_dep = world(DEAD, DEAD);
    let m_dep = w_dep.manager().await;
    let fb_srv = tool_caller().await;
    let pri_srv = tool_caller().await;
    m_dep.add_endpoint(w_dep.endpoint("fb-target", &fb_srv.url)).await.unwrap();
    let mut pri_entry = w_dep.endpoint("pri-dep", &pri_srv.url);
    pri_entry.fallbacks = vec!["fb-target".into()];
    pri_entry.allow_cross_origin_fallback = true;
    m_dep.add_endpoint(pri_entry).await.unwrap();

    let remove_err = format!("{:#}", m_dep.remove_endpoint("fb-target").await.unwrap_err());
    assert!(remove_err.contains("pri-dep") && remove_err.contains("fallbacks"), "{remove_err}");
    m_dep.remove_endpoint("pri-dep").await.unwrap();
    m_dep.remove_endpoint("fb-target").await.unwrap();
}

#[tokio::test]
async fn auto_model_endpoint_updates_manager_active_and_list_dynamically() {
    let models_json = r#"{
        "data": [
            {"id": "muse-glimmer-1.5-30b", "context_length": 131072, "shardio": {"availability_state": "temporarily_unavailable", "class": "reasoning", "supports_tools": true}},
            {"id": "bge-m3", "context_length": 8192, "shardio": {"availability_state": "available", "class": "embed", "supports_tools": false}},
            {"id": "qwen4-35b-a3b", "context_length": 32768, "shardio": {"availability_state": "available", "class": "reasoning", "supports_tools": true}},
            {"id": "gemma4-26b-a4b", "context_length": 65536, "shardio": {"availability_state": "available", "class": "mid", "supports_tools": true}}
        ]
    }"#;

    let fake = serve(vec![
        // 1. switch("shardio") -> check -> GET /v1/models
        Resp::json(200, models_json),
        // 2. switch("shardio") -> check -> POST /v1/chat/completions (calls `ping`)
        calls_the_tool(),
        // 3. chat() turn: gemma4-26b-a4b (preferred) fails 503 (+ 1 fast retry) -> refreshes /v1/models -> fails over to qwen4-35b-a3b!
        Resp::json(503, r#"{"error":{"message":"gemma4 worker draining"}}"#),
        Resp::json(503, r#"{"error":{"message":"gemma4 worker draining"}}"#),
        Resp::json(200, models_json),
        calls_the_tool(),
    ])
    .await;

    let mut w = world(DEAD, DEAD);
    w.ks.set_deployments(&[(FAST, "stopped", 0, 32768)]);
    w.config.model.endpoints = vec![EndpointEntry {
        name: "shardio".into(),
        base_url: fake.url.clone(),
        model: "auto".into(),
        context_tokens: 16384,
        prefer_models: vec!["gemma4-26b-a4b".into()],
        ..Default::default()
    }];

    let m = w.manager().await;
    // Before switching (`shardio` not yet active/resolved), `list()` shows `(auto)` and configured fallback context.
    let before_list = m.list().await.unwrap();
    let before_row = before_list.iter().find(|r| r.name == "shardio").unwrap();
    assert!(before_row.description.ends_with("(auto)"), "{before_row:?}");
    assert_eq!(before_row.context_tokens, Some(16384));

    // Switching runs `check`, discovers `gemma4-26b-a4b` (65536) via `prefer_models`, and immediately returns resolved ActiveModel!
    let (switched, _) = switch(&m, "shardio").await;
    let active = switched.unwrap();
    assert_eq!(active.recipe, "shardio");
    assert_eq!(active.model, "gemma4-26b-a4b");
    assert_eq!(active.context_tokens, 65536);

    let active_now = m.active().await.unwrap();
    assert_eq!(active_now.model, "gemma4-26b-a4b");
    assert_eq!(active_now.context_tokens, 65536);

    let after_list = m.list().await.unwrap();
    let after_row = after_list.iter().find(|r| r.name == "shardio").unwrap();
    assert!(
        after_row.description.contains("(auto -> gemma4-26b-a4b)"),
        "{after_row:?}"
    );
    assert_eq!(after_row.context_tokens, Some(65536));

    // Now run a chat call where `gemma4-26b-a4b` returns 503 and fails over to `qwen4-35b-a3b` (32768):
    // `Manager::active()` and `Manager::list()` dynamically reflect the new resolved model and 32768 context window!
    let client = m.client().await.unwrap();
    let (tx, _rx) = mpsc::channel(8);
    let out = client
        .chat(
            omakai_core::ChatRequest {
                messages: vec![omakai_core::Message::user("hi")],
                session_key: Some("s1".into()),
                ..Default::default()
            },
            tx,
            omakai_core::CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(out.message.tool_calls[0].name, "ping");

    let failed_over_active = m.active().await.unwrap();
    assert_eq!(failed_over_active.model, "qwen4-35b-a3b");
    assert_eq!(failed_over_active.context_tokens, 32768);

    let failed_over_list = m.list().await.unwrap();
    let failed_over_row = failed_over_list.iter().find(|r| r.name == "shardio").unwrap();
    assert!(
        failed_over_row.description.contains("(auto -> qwen4-35b-a3b)"),
        "{failed_over_row:?}"
    );
    assert_eq!(failed_over_row.context_tokens, Some(32768));
}
