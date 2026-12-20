use omakai_agent::{Origin, Store};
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
        let s = store.create_session("SYSTEM PROMPT", &tools(), &Origin::Desktop).unwrap();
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
    let s = store.create_session("S", &tools(), &Origin::Desktop).unwrap();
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
fn the_transcript_shows_what_a_call_did_and_whether_it_failed() {
    use omakai_core::ToolCall;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("omakai.db")).unwrap();
    let s = store.create_session("S", &tools(), &Origin::Desktop).unwrap();
    let call = |id: &str, name: &str, arguments: &str| ToolCall { id: id.into(), name: name.into(), arguments: arguments.into() };
    store.append(&s.id, &Message::user("go")).unwrap();
    let calls = vec![
        call("a", "shell", r#"{"command": "touch x"}"#),
        call("b", "call_tool", r#"{"name":"docs__search","arguments":{"q":"hi"}}"#),
        call("c", "load_skill", r#"{"name":"find-files"}"#),
        call("d", "odd", r#"{"one":1,"two":2}"#),
    ];
    store.append(&s.id, &Message::assistant("", calls)).unwrap();
    let denied = store.append(&s.id, &Message::tool_result("a".to_string(), "The user denied this action.".to_string())).unwrap();
    store.mark_failed(&s.id, denied).unwrap();
    for id in ["b", "c", "d"] {
        store.append(&s.id, &Message::tool_result(id.to_string(), "fine".to_string())).unwrap();
    }
    // What is sent to the model is the message as it was stored: the mark is beside it.
    assert_eq!(store.messages(&s.id, 0).unwrap()[2].1, Message::tool_result("a".to_string(), "The user denied this action.".to_string()));

    let (_, entries) = store.transcript(&s.id).unwrap();
    let view: Vec<(&str, bool)> = entries[1..].iter().map(|e| (e.text.lines().next().unwrap_or(""), e.failed)).collect();
    assert_eq!(
        view,
        [("touch x", true), (r#"docs__search {"q":"hi"}"#, false), ("find-files", false), (r#"{"one":1,"two":2}"#, false)]
    );
}

#[test]
fn a_channels_session_from_before_origins_is_given_to_it_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("omakai.db");
    let (old, own) = {
        let store = Store::open(&path).unwrap();
        assert!(!store.origin_was_added(), "a new database has origins from the start");
        (store.create_session("S", &tools(), &Origin::Desktop).unwrap().id, store.create_session("S", &tools(), &Origin::Trigger).unwrap().id)
    };
    // As a version without origins and without failure marks left it.
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch("ALTER TABLE sessions DROP COLUMN origin; ALTER TABLE messages DROP COLUMN failed;").unwrap();
    drop(conn);

    let store = Store::open(&path).unwrap();
    assert!(store.origin_was_added());
    assert!(store.adopt_channel_session(&old, "telegram").unwrap());
    assert_eq!(store.session(&old).unwrap().unwrap().origin, "channel:telegram");
    assert!(!store.adopt_channel_session(&old, "whatsapp").unwrap(), "an origin that is set stays");
    assert!(!store.adopt_channel_session("missing", "telegram").unwrap());
    assert_eq!(store.session(&own).unwrap().unwrap().origin, "desktop", "untouched sessions read as the desktop's");
    assert!(store.transcript(&old).is_ok(), "the failure mark was added back");
    drop(store);
    assert!(!Store::open(&path).unwrap().origin_was_added());
}

#[test]
fn list_is_newest_first_and_limited() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("omakai.db")).unwrap();
    let a = store.create_session("S", &[], &Origin::Desktop).unwrap();
    let b = store.create_session("S", &[], &Origin::Desktop).unwrap();
    assert_ne!(a.id, b.id);
    store.append(&a.id, &Message::user(format!("{} tail", "long title ".repeat(20)))).unwrap();
    store.append(&b.id, &Message::user("b")).unwrap();

    let list = store.list(10, false).unwrap();
    assert_eq!(list.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), [b.id.as_str(), a.id.as_str()]);
    assert!(list[1].title.chars().count() <= 60, "long titles are cut");
    assert!(list[0].updated_at > 1_700_000_000);
    assert_eq!(store.list(1, false).unwrap().len(), 1);
}

#[test]
fn a_session_keeps_its_origin_and_the_list_shows_desktop_sessions_unless_asked_for_all() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("omakai.db");
    let store = Store::open(&path).unwrap();
    let mine = store.create_session("S", &[], &Origin::Desktop).unwrap();
    let chat = store.create_session("S", &[], &Origin::Channel("telegram".into())).unwrap();
    let job = store.create_session("S", &[], &Origin::Trigger).unwrap();
    assert_eq!((mine.origin.as_str(), chat.origin.as_str(), job.origin.as_str()), ("desktop", "channel:telegram", "trigger"));
    // The desktop session is the oldest: the channel and the trigger were used after it.
    for s in [&mine, &chat, &job] {
        store.append(&s.id, &Message::user("hello")).unwrap();
    }

    let ids = |list: Vec<omakai_core::proto::SessionInfo>| list.into_iter().map(|s| (s.id, s.origin)).collect::<Vec<_>>();
    assert_eq!(ids(store.list(10, false).unwrap()), [(mine.id.clone(), "desktop".to_string())]);
    assert_eq!(ids(store.list(1, false).unwrap()), [(mine.id.clone(), "desktop".to_string())], "what --continue asks for");
    assert_eq!(
        ids(store.list(10, true).unwrap()),
        [(job.id.clone(), "trigger".to_string()), (chat.id.clone(), "channel:telegram".to_string()), (mine.id.clone(), "desktop".to_string())]
    );

    // Any session opens by its id, and says where it came from; later turns do not change that.
    assert_eq!(store.transcript(&chat.id).unwrap().0.origin, "channel:telegram");
    drop(store);
    let store = Store::open(&path).unwrap();
    assert_eq!(store.session(&chat.id).unwrap().unwrap().origin, "channel:telegram");
    assert_eq!(store.session(&job.id).unwrap().unwrap().origin, "trigger");
}

#[test]
fn a_database_from_before_origins_is_migrated_and_its_sessions_are_the_desktops() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("omakai.db");
    {
        // The table as it was before the `origin` column.
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions(
                id TEXT PRIMARY KEY, title TEXT NOT NULL DEFAULT '', created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
                system_prompt TEXT NOT NULL, tools TEXT NOT NULL, cut_seq INTEGER NOT NULL DEFAULT 0, tainted INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE messages(session TEXT NOT NULL REFERENCES sessions(id), seq INTEGER NOT NULL, role TEXT NOT NULL, json TEXT NOT NULL,
                PRIMARY KEY(session, seq)) WITHOUT ROWID;
             INSERT INTO sessions(id, title, created_at, updated_at, system_prompt, tools) VALUES ('old1', 'Before', 1000, 1000, 'S', '[]');",
        )
        .unwrap();
    }
    let store = Store::open(&path).unwrap();
    let old = store.session("old1").unwrap().expect("the old session is still there");
    assert_eq!((old.origin.as_str(), old.system_prompt.as_str()), ("desktop", "S"));
    assert_eq!(store.list(10, false).unwrap().iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["old1"]);
    let chat = store.create_session("S", &[], &Origin::Channel("whatsapp".into())).unwrap();
    assert_eq!(store.session(&chat.id).unwrap().unwrap().origin, "channel:whatsapp");
    // Opening it again changes nothing.
    drop(store);
    let store = Store::open(&path).unwrap();
    assert_eq!(store.list(10, true).unwrap().len(), 2);
    assert_eq!(store.list(10, false).unwrap().len(), 1);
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
        let s = store.create_session("S", &[], &Origin::Desktop).unwrap();
        assert_eq!(s.space, None);
        store.set_space(&s.id, Some("japan-trip")).unwrap();
        s.id
    };
    let reopened = Store::open(&db).unwrap();
    assert_eq!(reopened.session(&session_id).unwrap().unwrap().space.as_deref(), Some("japan-trip"));
    assert_eq!(reopened.list(10, false).unwrap()[0].space.as_deref(), Some("japan-trip"));
}

/// The `origin` and `space` columns arrived separately, so a database may have either, both
/// or neither. Each is added on its own, and the rows already there keep what they had.
#[test]
fn a_database_with_only_one_of_origin_and_space_gets_the_other() {
    for (dropped, kept_origin, kept_space) in [("space", "channel:telegram", None), ("origin", "desktop", Some("japan-trip"))] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("omakai.db");
        let id = {
            let store = Store::open(&path).unwrap();
            let s = store.create_session("S", &[], &Origin::Channel("telegram".into())).unwrap();
            store.set_space(&s.id, Some("japan-trip")).unwrap();
            s.id
        };
        rusqlite::Connection::open(&path).unwrap().execute_batch(&format!("ALTER TABLE sessions DROP COLUMN {dropped};")).unwrap();

        let store = Store::open(&path).unwrap();
        assert_eq!(store.origin_was_added(), dropped == "origin");
        let old = store.session(&id).unwrap().expect("the session is still there");
        assert_eq!((old.origin.as_str(), old.space.as_deref()), (kept_origin, kept_space), "without {dropped}");
        store.set_space(&id, Some("inbox")).unwrap();
        // Opening it again changes nothing.
        drop(store);
        let store = Store::open(&path).unwrap();
        assert!(!store.origin_was_added());
        assert_eq!(store.session(&id).unwrap().unwrap().space.as_deref(), Some("inbox"));
    }
}

#[test]
fn allowed_sites_persist_across_reopen_and_can_be_revoked() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("omakai.db");
    {
        let store = Store::open(&db).unwrap();
        assert!(!store.is_site_allowed("example.org"));
        store.allow_site("example.org").unwrap();
        store.allow_site("docs.test").unwrap();
        assert!(store.is_site_allowed("example.org"));
        let listed = store.list_allowed_sites().unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().all(|s| s.allowed_at > 1_600_000_000), "seconds, not milliseconds: {listed:?}");
        assert!(listed.iter().all(|s| s.allowed_at < 100_000_000_000), "seconds, not milliseconds: {listed:?}");
    }
    let reopened = Store::open(&db).unwrap();
    assert!(reopened.is_site_allowed("example.org"));
    assert!(reopened.is_site_allowed("docs.test"));
    assert!(reopened.revoke_site("example.org").unwrap());
    assert!(!reopened.is_site_allowed("example.org"));
    assert!(!reopened.revoke_site("example.org").unwrap());
}

#[test]
fn a_database_from_before_allowed_sites_gets_the_table_and_stays_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("omakai.db");
    let id = {
        let store = Store::open(&db).unwrap();
        store.create_session("p", &[], &Origin::Desktop).unwrap().id
    };
    // What an earlier version left behind: sessions, and no table of sites.
    rusqlite::Connection::open(&db).unwrap().execute_batch("DROP TABLE allowed_sites;").unwrap();
    let store = Store::open(&db).unwrap();
    assert!(store.session(&id).unwrap().is_some(), "what was there is kept");
    assert!(store.list_allowed_sites().unwrap().is_empty());
    store.allow_site("example.org").unwrap();
    assert!(store.is_site_allowed("example.org"));
    assert_eq!(std::fs::metadata(&db).unwrap().permissions().mode() & 0o777, 0o600);
}

#[test]
fn image_cut_seq_persists_monotonically_across_reopen_and_migrates_old_db() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("omakai.db");
    let id = {
        let store = Store::open(&db).unwrap();
        let s = store.create_session("S", &tools(), &Origin::Desktop).unwrap();
        assert_eq!(s.image_cut_seq, 0);
        assert_eq!(store.image_cut(&s.id).unwrap(), 0);
        store.set_image_cut(&s.id, 7).unwrap();
        assert_eq!(store.image_cut(&s.id).unwrap(), 7);
        assert_eq!(store.session(&s.id).unwrap().unwrap().image_cut_seq, 7);
        // Never moves backward.
        store.set_image_cut(&s.id, 3).unwrap();
        assert_eq!(store.image_cut(&s.id).unwrap(), 7);
        assert!(store.image_cut("missing").is_err());
        assert!(store.set_image_cut("missing", 1).is_err());
        s.id
    };

    // Survives Store reopen.
    let reopened = Store::open(&db).unwrap();
    assert_eq!(reopened.image_cut(&id).unwrap(), 7);
    assert_eq!(reopened.session(&id).unwrap().unwrap().image_cut_seq, 7);
    drop(reopened);

    // Older database without `image_cut_seq` migrates idempotently.
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch("ALTER TABLE sessions DROP COLUMN image_cut_seq;")
        .unwrap();
    let migrated = Store::open(&db).unwrap();
    assert_eq!(migrated.image_cut(&id).unwrap(), 0);
    migrated.set_image_cut(&id, 11).unwrap();
    drop(migrated);
    let again = Store::open(&db).unwrap();
    assert_eq!(again.image_cut(&id).unwrap(), 11);
}

#[test]
fn dropped_messages_returns_only_compacted_rows_for_that_session() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("omakai.db")).unwrap();

    let a = store.create_session("S", &tools(), &Origin::Desktop).unwrap();
    let b = store.create_session("S", &tools(), &Origin::Desktop).unwrap();

    for text in ["a-one", "a-two", "a-three"] {
        store.append(&a.id, &Message::user(text)).unwrap();
        store.append(&a.id, &Message::assistant(format!("reply-{text}"), vec![])).unwrap();
    }
    for text in ["b-one", "b-two"] {
        store.append(&b.id, &Message::user(text)).unwrap();
        store.append(&b.id, &Message::assistant(format!("reply-{text}"), vec![])).unwrap();
    }

    // Before compaction, cut_seq == 0 yields nothing.
    assert!(store.dropped_messages(&a.id).unwrap().is_empty());
    assert!(store.dropped_messages("nonexistent").unwrap().is_empty());

    // Compact session A at seq 5 (drops 1..=4) and session B at seq 3 (drops 1..=2).
    store.set_cut(&a.id, 5).unwrap();
    store.set_cut(&b.id, 3).unwrap();

    let dropped_a = store.dropped_messages(&a.id).unwrap();
    let seqs_a: Vec<i64> = dropped_a.iter().map(|(seq, _)| *seq).collect();
    assert_eq!(seqs_a, [1, 2, 3, 4]);
    assert!(dropped_a.iter().all(|(_, m)| !m.content.contains("b-") && !m.content.contains("a-three")));

    let dropped_b = store.dropped_messages(&b.id).unwrap();
    let seqs_b: Vec<i64> = dropped_b.iter().map(|(seq, _)| *seq).collect();
    assert_eq!(seqs_b, [1, 2]);
    assert!(dropped_b.iter().all(|(_, m)| !m.content.contains("a-") && !m.content.contains("b-two")));
}
