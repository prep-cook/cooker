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
    rewrite(&path, "requests", json!({"proxy-url": "not a url"}));
    rewrite(&path, "routing", json!({"session-affinity-ttl": "soon"}));
    rewrite(&path, "two", json!({"key": "fake-client-one"}));
    rewrite(&path, "three", json!({"key": "fake client"}));

    let store = ConfigStore::open(&path).unwrap();
    store.load().unwrap();
    // Unrelated resources, and the bad one itself with its value kept.
    let edits = [
        put("setting", "server", json!({"port": 8317})),
        put(
            "setting",
            "requests",
            json!({"proxy-url": "not a url", "passthrough-headers": true}),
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
    let file = "requests: {proxy-url: not a url}\naccess: {api-keys: ['fake-client-key ']}\n";
    store.import_yaml(file, "import", "").unwrap();
    let port = put("setting", "server", json!({"port": 8317}));
    store.commit(&[port], "test", "", false).unwrap();
    let moved = put("setting", "requests", json!({"proxy-url": "still not a url"}));
    let error = store.commit(&[moved], "test", "", false).unwrap_err();
    assert_eq!((error.status, error.code), (400, "invalid_value"));
}
