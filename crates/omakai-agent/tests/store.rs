use omakai_agent::Store;
use omakai_core::{Message, ToolCall, ToolSpec};
use serde_json::json;

fn tools() -> Vec<ToolSpec> {
    vec![ToolSpec {
        name: "omarchy".into(),
        description: "Run a command".into(),
        // Key order is deliberately not alphabetical: it must survive the round trip.
        parameters: json!({"type": "object", "required": ["command"], "properties": {"zeta": {}, "alpha": {}}}),
    }]
}

#[test]
fn round_trip_survives_reopening_byte_for_byte() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested").join("omakai.db");
    let messages = vec![
        Message::user("<context>\ndate: today\n</context>\n\nset the theme"),
        Message::assistant("", vec![ToolCall { id: "c1".into(), name: "omarchy".into(), arguments: "{ \"command\":\"x\" }".into() }]),
        Message::tool_result("c1", "ok ✓"),
        Message::assistant("Done.", vec![]),
    ];
    let id = {
        let store = Store::open(&path).unwrap();
        let s = store.create_session("SYSTEM PROMPT", &tools()).unwrap();
        for (i, m) in messages.iter().enumerate() {
            assert_eq!(store.append(&s.id, m).unwrap(), i as i64 + 1);
        }
        s.id
    };

    let store = Store::open(&path).unwrap();
    let s = store.session(&id).unwrap().expect("session exists after reopening");
    assert_eq!(s.system_prompt, "SYSTEM PROMPT");
    assert_eq!(serde_json::to_string(&s.tools).unwrap(), serde_json::to_string(&tools()).unwrap());
    assert_eq!(s.cut_seq, 0);
    let loaded = store.messages(&id, 0).unwrap();
    assert_eq!(loaded.iter().map(|(seq, _)| *seq).collect::<Vec<_>>(), [1, 2, 3, 4]);
    for ((_, got), want) in loaded.iter().zip(&messages) {
        assert_eq!(serde_json::to_string(got).unwrap(), serde_json::to_string(want).unwrap());
    }
    assert!(store.session("nope").unwrap().is_none());
    assert!(store.append("nope", &Message::user("x")).is_err());
}

#[test]
fn cut_point_hides_old_messages_from_replay_but_not_from_the_transcript() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("omakai.db")).unwrap();
    let s = store.create_session("S", &tools()).unwrap();
    for text in ["one", "two", "three"] {
        store.append(&s.id, &Message::user(text)).unwrap();
        store.append(&s.id, &Message::assistant("ok", vec![])).unwrap();
    }
    store.set_cut(&s.id, 3).unwrap();
    let s = store.session(&s.id).unwrap().unwrap();
    assert_eq!(s.cut_seq, 3);
    let replay = store.messages(&s.id, s.cut_seq).unwrap();
    assert_eq!(replay.len(), 4);
    assert_eq!(replay[0].1.content, "two");

    let (info, entries) = store.transcript(&s.id).unwrap();
    assert_eq!(info.turns, 3);
    assert_eq!(info.title, "one");
    assert_eq!(entries.len(), 6);
}

#[test]
fn list_is_newest_first_and_limited() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("omakai.db")).unwrap();
    let a = store.create_session("S", &[]).unwrap();
    let b = store.create_session("S", &[]).unwrap();
    assert_ne!(a.id, b.id);
    store.append(&a.id, &Message::user(format!("{} tail", "long title ".repeat(20)))).unwrap();
    store.append(&b.id, &Message::user("b")).unwrap();

    let list = store.list(10).unwrap();
    assert_eq!(list.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), [b.id.as_str(), a.id.as_str()]);
    assert!(list[1].title.chars().count() <= 60, "long titles are cut");
    assert!(list[0].updated_at > 1_700_000_000);
    assert_eq!(store.list(1).unwrap().len(), 1);
}

#[cfg(unix)]
#[test]
fn database_and_parent_directory_have_private_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("state");
    let db = nested.join("omakai.db");
    let _store = Store::open(&db).unwrap();
    assert_eq!(std::fs::metadata(&nested).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(std::fs::metadata(&db).unwrap().permissions().mode() & 0o777, 0o600);
}

#[test]
fn session_space_persists_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("omakai.db");
    let session_id = {
        let store = Store::open(&db).unwrap();
        let s = store.create_session("S", &[]).unwrap();
        assert_eq!(s.space, None);
        store.set_space(&s.id, Some("japan-trip")).unwrap();
        s.id
    };
    let reopened = Store::open(&db).unwrap();
    assert_eq!(reopened.session(&session_id).unwrap().unwrap().space.as_deref(), Some("japan-trip"));
    assert_eq!(reopened.list(10).unwrap()[0].space.as_deref(), Some("japan-trip"));
}
