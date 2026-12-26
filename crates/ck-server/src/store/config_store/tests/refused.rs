//! A database stored before a value was refused still opens and can be edited.

use super::*;

/// Stores `spec` as the resource `id` behind the write checks.
fn rewrite(path: &Path, id: &str, spec: Json) {
    let conn = Connection::open(path).unwrap();
    let changed = conn
        .execute(
            "UPDATE resource SET spec = ?1 WHERE id = ?2",
            params![spec.to_string(), id],
        )
        .unwrap();
    assert_eq!(changed, 1, "{id}");
}

#[test]
fn a_database_holding_refused_values_opens_and_takes_edits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.db");
    let store = ConfigStore::open(&path).unwrap();
    let first = [
        put("setting", "requests", json!({"proxy-url": "direct"})),
        put("setting", "routing", json!({"session-affinity-ttl": "1h"})),
        put("client-key", "one", json!({"key": "fake-client-one"})),
        put("client-key", "two", json!({"key": "fake-client-two"})),
        put("client-key", "three", json!({"key": "fake-client-three"})),
    ];
    store.commit(&first, "test", "", false).unwrap();
    drop(store);
    rewrite(&path, "routing", json!({"session-affinity-ttl": "soon"}));
    rewrite(&path, "three", json!({"key": "fake client"}));

    let store = ConfigStore::open(&path).unwrap();
    store.load().unwrap();
    // Unrelated resources, and the bad one itself with its value kept.
    let edits = [
        put("setting", "server", json!({"port": 8317})),
        put(
            "setting",
            "routing",
            json!({"session-affinity-ttl": "soon", "session-affinity": true}),
        ),
        put("client-key", "four", json!({"key": "fake-client-four"})),
    ];
    for edit in edits {
        let kept = store.commit(std::slice::from_ref(&edit), "test", "", true);
        assert!(kept.is_ok(), "{kept:?}");
    }
    let third = put("client-key", "four", json!({"key": "fake-client-one"}));
    let error = store.commit(&[third], "test", "", false).unwrap_err();
    assert_eq!((error.status, error.code), (409, "duplicate_key"));
    let moved = put("setting", "requests", json!({"proxy-url": "still not a url"}));
    let error = store.commit(&[moved], "test", "", false).unwrap_err();
    assert_eq!((error.status, error.code), (400, "invalid_value"));
    store
        .commit(
            &[put("setting", "requests", json!({"proxy-url": "direct"}))],
            "test",
            "",
            false,
        )
        .unwrap();
}

/// A config file from before values were refused still starts the server.
#[test]
fn a_first_import_takes_refused_values() {
    let dir = tempfile::tempdir().unwrap();
    let store = ConfigStore::open(&dir.path().join("config.db")).unwrap();
    let file = "routing: {session-affinity-ttl: soon}\naccess: {api-keys: ['fake-client-key ']}\n";
    store.import_yaml(file, "import", "").unwrap();
    let port = put("setting", "server", json!({"port": 8317}));
    store.commit(&[port], "test", "", false).unwrap();
    let moved = put("setting", "requests", json!({"proxy-url": "still not a url"}));
    let error = store.commit(&[moved], "test", "", false).unwrap_err();
    assert_eq!((error.status, error.code), (400, "invalid_value"));
}

#[test]
fn a_stored_bad_proxy_or_repeated_key_is_refused_at_load() {
    let cases = [
        ("requests", json!({"proxy-url": "not a url"}), "requests.proxy-url must"),
        ("two", json!({"key": "fake-client-one"}), "repeats access.api-keys[0]"),
    ];
    for (id, spec, said) in cases {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.db");
        let store = ConfigStore::open(&path).unwrap();
        let first = [
            put("setting", "requests", json!({"proxy-url": "direct"})),
            put("client-key", "one", json!({"key": "fake-client-one"})),
            put("client-key", "two", json!({"key": "fake-client-two"})),
        ];
        store.commit(&first, "test", "", false).unwrap();
        drop(store);
        rewrite(&path, id, spec);

        let fault = ConfigStore::open(&path).unwrap().load().err().expect(id);
        assert!(fault.message.contains(said), "{}", fault.message);
    }
}
