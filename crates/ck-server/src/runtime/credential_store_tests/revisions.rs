//! Revisions across reloads and attempt results.

use super::*;

#[test]
fn reconcile_keeps_unchanged_revisions_and_never_reuses_old_ones() {
    let store = test_store(vec![cred("a.json", "claude", false), cred("b.json", "claude", false)]);
    let a = store.get("a.json").unwrap();
    let b = store.get("b.json").unwrap();
    store.reconcile(vec![cred("a.json", "claude", false)]);
    assert!(
        Arc::ptr_eq(&store.get("a.json").unwrap(), &a),
        "unchanged credential kept as is"
    );
    assert!(store.get("b.json").is_none());
    store.reconcile(vec![cred("a.json", "claude", false), cred("b.json", "claude", false)]);
    assert!(
        store.get("b.json").unwrap().revision > b.revision,
        "re-created credential gets a new revision"
    );
}

#[test]
fn model_prices_reload_publishes_new_group_prices_without_changing_dispatch_revision() {
    let synthesize = |multiplier| {
        let config = Config::parse(&format!(
            "api-keys:\n  codex:\n    - keys: [{{api-key: fixture}}]\n      base-url: https://fixture.invalid\n      prices: {{multiplier: {multiplier}}}\n"
        ))
        .unwrap();
        ck_provider::credentials::from_config(&config)
    };
    let store = test_store(synthesize(1));
    let old = store.snapshot()[0].clone();
    store.reconcile(synthesize(2));
    let new = store.get(&old.id).unwrap();
    assert_eq!(old.revision, new.revision);
    assert!(store.can_dispatch(&old));
    let multiplier = |c: &Credential| c.group_prices.as_ref().unwrap().multiplier.unwrap().to_string();
    assert_eq!(multiplier(&old), "1");
    assert_eq!(multiplier(&new), "2");
}

/// Relay sessions have no file or config entry: a set replacement keeps them.
#[test]
fn reconcile_keeps_runtime_only_credentials() {
    let store = test_store(vec![cred("a.json", "claude", false)]);
    assert!(store.add_runtime(Credential::relay_session("relay")));
    let relay = store.get("relay").unwrap();
    store.reconcile(Vec::new());
    assert!(Arc::ptr_eq(&store.get("relay").unwrap(), &relay));
    assert!(store.get("a.json").is_none());
}

#[test]
fn attribute_only_reload_changes_priority_and_rejects_stale_outcome() {
    let a = cred("a.json", "claude", false);
    let mut b = cred("b.json", "claude", false);
    b.attributes.insert("priority".into(), "1".into());
    let store = test_store(vec![a.clone(), b.clone()]);
    let old = select(&store, "claude").unwrap();
    assert_eq!(old.credential().id, "b.json");
    let revision = old.credential().revision;
    b.attributes.insert("priority".into(), "2".into());
    store.reconcile(vec![a, b]);
    assert!(store.get("b.json").unwrap().revision > revision);
    old.fail(ExecError::local(401, FailureScope::Credential, "expired"));
    let current = select(&store, "claude").unwrap();
    assert_eq!(
        current.credential().id,
        "b.json",
        "stale outcome must not cool new revision"
    );
    assert_eq!(current.credential().attributes["priority"], "2");
    current.complete(Outcome::Success);
    assert_eq!(store.stats().failure, 1);
    assert_eq!(store.stats().success, 1);
}

#[test]
fn stale_lease_cannot_poison_deleted_and_recreated_credential() {
    let credential = cred("a.json", "claude", false);
    let store = test_store(vec![credential.clone()]);
    let old = select(&store, "claude").unwrap();
    store.reconcile(Vec::new());
    store.reconcile(vec![credential]);
    old.fail(ExecError::local(429, FailureScope::Credential, "quota"));
    select(&store, "claude").unwrap().complete(Outcome::Success);
    assert_eq!(store.stats().failure, 1);
    assert_eq!(store.stats().success, 1);
}

/// A normalization whose stored document moved since the load writes nothing and is not
/// marked done.
#[test]
fn normalization_leaves_a_document_saved_since_the_load() {
    let (dir, cfg, store) = stalled_store("moved-document", &["a.json"]);
    let backend = store.credential_backend();
    store.note_loaded(&backend.scan(&cfg).unwrap().read);
    let path = dir.join("a.json");
    let saved = br#"{"type":"claude","access_token":"saved since"}"#;
    backend.save(&path, saved).unwrap();
    store.persist_credential(&store.get("a.json").unwrap()).unwrap();
    assert_eq!(backend.read(&path).unwrap().as_deref(), Some(saved.as_slice()));
    assert!(!store.persisted.lock().unwrap().contains_key("a.json"));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Go `Manager.persist` after `MarkResult`: the auth file gains `"disabled": false`
/// in `json.Marshal` form (sorted keys, exact integers, HTML escaping, no newline)
/// once, and is not rewritten while it already holds that JSON.
#[test]
fn first_use_persists_disabled_in_go_marshal_form() {
    let dir = std::env::temp_dir().join(format!(
        "persist-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("a.json");
    let original = "{\"type\":\"claude\",\"email\":\"a<b>@x.invalid\",\"n\":1.50,\"big\":1e3,\"nested\":{\"z\":9007199254740993,\"a\":[true,null]}}\n";
    std::fs::write(&path, original).unwrap();
    let metadata: Map<String, Value> = serde_json::from_str(original).unwrap();
    let store = test_store(vec![
        ck_provider::credentials::from_document(&dir, &path, metadata)
            .unwrap()
            .unwrap(),
    ]);
    let revision = store.get("a.json").unwrap().revision;
    select_model(&store, "claude", "m", &[])
        .unwrap()
        .complete(Outcome::Success);
    let written = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        written,
        r#"{"big":1000,"disabled":false,"email":"a\u003cb\u003e@x.invalid","n":1.5,"nested":{"a":[true,null],"z":9007199254740993},"type":"claude"}"#
    );
    let current = store.get("a.json").unwrap();
    assert_eq!(current.revision, revision, "a neutral write keeps the revision");
    assert_eq!(current.metadata.get("disabled"), Some(&Value::Bool(false)));
    assert_eq!(current.metadata.get("big"), Some(&Value::from(1000)));
    // The watcher's reload of the written file changes nothing.
    let reloaded: Map<String, Value> = serde_json::from_str(&written).unwrap();
    store.reconcile(vec![
        ck_provider::credentials::from_document(&dir, &path, reloaded)
            .unwrap()
            .unwrap(),
    ]);
    assert_eq!(store.get("a.json").unwrap().revision, revision);
    // Same JSON in another layout is left alone.
    store
        .credential_backend()
        .save(&path, b"{\"type\":\"claude\", \"disabled\":false}")
        .unwrap();
    let mut metadata = Map::new();
    metadata.insert("type".into(), "claude".into());
    metadata.insert("disabled".into(), false.into());
    store.reconcile(vec![
        ck_provider::credentials::from_document(&dir, &path, metadata)
            .unwrap()
            .unwrap(),
    ]);
    select_model(&store, "claude", "m", &[])
        .unwrap()
        .complete(Outcome::Success);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "{\"type\":\"claude\", \"disabled\":false}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A result recorded after a refresh committed a newer revision must not write the
/// older token back (Go persists under the manager lock with generation checks).
#[test]
fn stale_result_does_not_overwrite_a_refreshed_credential() {
    let dir = std::env::temp_dir().join(format!(
        "stale-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("a.json");
    std::fs::write(&path, r#"{"type":"claude","access_token":"old"}"#).unwrap();
    let metadata: Map<String, Value> = serde_json::from_str(r#"{"type":"claude","access_token":"old"}"#).unwrap();
    let store = test_store(vec![
        ck_provider::credentials::from_document(&dir, &path, metadata)
            .unwrap()
            .unwrap(),
    ]);
    let stale = store.get("a.json").unwrap();
    let mut patch = MetadataPatch::default();
    patch.set.insert("access_token".into(), "new".into());
    store.apply_patch("a.json", stale.revision, &patch).unwrap();
    let refreshed = std::fs::read_to_string(&path).unwrap();
    store.persist_credential(&stale).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), refreshed);
    assert!(refreshed.contains("\"new\"") && refreshed.contains("\"disabled\":false"));
    let _ = std::fs::remove_dir_all(&dir);
}
