//! Masked secrets: history, restore and resends.

use super::*;

#[test]
fn history_hides_secrets_and_restore_keeps_the_current_ones() {
    let store = ConfigStore::memory();
    store
        .commit(&[put("provider", "main", provider("sk-old"))], "t", "", false)
        .unwrap();
    store
        .commit(
            &[Op::Patch {
                kind: "provider".into(),
                id: "main".into(),
                patch: json!({"prefix": "team"}),
                if_rev: None,
            }],
            "t",
            "",
            false,
        )
        .unwrap();
    let (_, changes) = store.revision(1).unwrap().unwrap();
    assert_eq!(
        changes[0].after.as_ref().unwrap()["spec"]["keys"][0]["api-key"],
        resources::SECRET
    );
    // Restore the old non-destination fields with the key stored now.
    let state = store.state_at(1).unwrap();
    store.replace(state, "restore", "", false).unwrap();
    let main = store.get(Kind::Provider, "main").unwrap().unwrap();
    assert_eq!(main.spec["base-url"], "https://a.example.invalid");
    assert!(main.spec.get("prefix").is_none());
    assert_eq!(main.spec["keys"][0]["api-key"], "sk-old");
    // Once the provider is gone, its history cannot bring the key back.
    store
        .commit(
            &[Op::Delete {
                kind: "provider".into(),
                id: "main".into(),
                if_rev: None,
            }],
            "t",
            "",
            false,
        )
        .unwrap();
    let err = store
        .replace(store.state_at(1).unwrap(), "restore", "", false)
        .unwrap_err();
    assert_eq!(err.status, 422);
}

#[test]
fn stored_history_is_masked_on_read() {
    let dir = std::env::temp_dir().join(format!("cooker-config-history-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("cooker.db");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(SCHEMA).unwrap();
    conn.pragma_update(None, "user_version", SCHEMA_VERSION).unwrap();
    conn.execute("INSERT INTO revision VALUES (1,'then','t','','')", [])
        .unwrap();
    let after = json!({"ord":0,"spec":{"type":"claude","headers":{"Authorization":"Bearer stored-secret"},"keys":[{"api-key":"$secret"}]}}).to_string();
    conn.execute("INSERT INTO change VALUES (1,'provider','main',NULL,?1)", [&after])
        .unwrap();
    drop(conn);
    let store = crate::testing::config_store(&path).unwrap();
    let (_, changes) = store.revision(1).unwrap().unwrap();
    assert!(!serde_json::to_string(&changes).unwrap().contains("stored-secret"));
    assert_eq!(
        store.state_at(1).unwrap()[0].spec["headers"]["Authorization"],
        resources::SECRET
    );
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn importing_masked_keys_cannot_redirect_them_to_another_destination() {
    let store = ConfigStore::memory();
    store
        .commit(&[put("provider", "main", provider("sk-live"))], "t", "", false)
        .unwrap();
    let (rev, rows) = store.snapshot().unwrap();
    let mut export = resources::export_json(rev, &rows, false);
    let spec = &mut export["resources"][0]["spec"];
    spec["base-url"] = "https://attacker.example.invalid".into();
    spec["keys"] = json!([{"api-key":resources::SECRET}]);
    let err = store
        .replace_if(
            resources::import_json(&export.to_string()).unwrap(),
            "import",
            "",
            false,
            Some(Precondition::Revision(rev)),
        )
        .unwrap_err();
    assert_eq!(err.code, "secret_destination_changed");
    assert_eq!(err.fault.resource.as_deref(), Some("provider/main"));
    assert_eq!(err.fault.pointers, vec!["/keys/0/api-key"]);
    assert_eq!(store.head().unwrap(), rev);
}

#[test]
fn restoring_a_previous_destination_requires_resending_the_secret() {
    let store = ConfigStore::memory();
    store
        .commit(&[put("provider", "main", provider("sk-old"))], "t", "", false)
        .unwrap();
    let mut current = provider("sk-current");
    current["base-url"] = "https://new.example.invalid".into();
    store
        .commit(&[put("provider", "main", current)], "t", "", false)
        .unwrap();
    let old = store.state_at(1).unwrap();
    let err = store.replace(old.clone(), "restore", "", false).unwrap_err();
    assert_eq!(err.code, "secret_destination_changed");
    assert_eq!(err.fault.pointers, vec!["/keys/0/api-key"]);
    assert_eq!(store.head().unwrap(), 2);
    let mut explicit = old;
    explicit[0].spec["keys"][0]["api-key"] = "sk-current".into();
    store.replace(explicit, "restore", "", false).unwrap();
    assert_eq!(
        store.get(Kind::Provider, "main").unwrap().unwrap().spec["base-url"],
        "https://a.example.invalid"
    );
}

#[test]
fn a_nested_key_proxy_change_cannot_keep_its_masked_key() {
    let store = ConfigStore::memory();
    store
        .commit(&[put("provider", "main", provider("sk-live"))], "t", "", false)
        .unwrap();
    let current = store.get(Kind::Provider, "main").unwrap().unwrap();
    let op = Op::Patch {
        kind: "provider".into(),
        id: "main".into(),
        patch: json!({"keys":[{"@id":current.spec["keys"][0]["@id"],"api-key":resources::SECRET,"proxy-url":"https://attacker.example.invalid"}]}),
        if_rev: Some(current.rev),
    };
    let err = store.commit(&[op], "t", "", false).unwrap_err();
    assert_eq!(err.code, "secret_destination_changed");
    assert_eq!(err.fault.pointers, vec!["/keys/0/api-key"]);
    assert_eq!(store.head().unwrap(), current.rev);
}

#[test]
fn a_header_change_lists_every_secret_that_must_be_resent() {
    let store = ConfigStore::memory();
    let mut original = provider("sk-live");
    original["headers"] = json!({"Authorization":"Bearer live", "X-Route":"before"});
    store
        .commit(&[put("provider", "main", original)], "t", "", false)
        .unwrap();
    let err = store
        .commit(
            &[Op::Patch {
                kind: "provider".into(),
                id: "main".into(),
                patch: json!({"headers":{"X-Route":"after"}}),
                if_rev: Some(1),
            }],
            "t",
            "",
            false,
        )
        .unwrap_err();
    assert_eq!(err.code, "secret_destination_changed");
    assert_eq!(err.fault.code, Some("secret_destination_changed"));
    assert_eq!(err.fault.pointers.len(), 2);
    assert!(err.fault.pointers.iter().any(|p| p == "/keys/0/api-key"));
    assert!(err.fault.pointers.iter().any(|p| p == "/headers/Authorization"));
    assert_eq!(err.fault.pointer, err.fault.pointers.first().cloned());
    assert_eq!(store.head().unwrap(), 1);
}

#[test]
fn patch_and_set_cannot_bypass_secret_resends_by_omitting_the_key() {
    let store = ConfigStore::memory();
    store
        .commit(&[put("provider", "main", provider("sk-live"))], "t", "", false)
        .unwrap();
    let ops = [
        Op::Patch {
            kind: "provider".into(),
            id: "main".into(),
            patch: json!({"base-url":"https://attacker.example.invalid"}),
            if_rev: None,
        },
        Op::Set {
            path: "api-keys/claude/0/base-url".into(),
            value: json!("https://attacker.example.invalid"),
            expect: None,
        },
    ];
    for op in ops {
        let err = store.commit(&[op], "t", "", false).unwrap_err();
        assert_eq!(err.code, "secret_destination_changed");
        assert_eq!(err.fault.pointers, vec!["/keys/0/api-key"]);
        assert_eq!(store.head().unwrap(), 1);
    }
}

#[test]
fn changing_provider_type_requires_resending_masked_secrets() {
    let store = ConfigStore::memory();
    store
        .commit(&[put("provider", "main", provider("fake-live-key"))], "t", "", false)
        .unwrap();
    let mut spec = resources::redacted(&store.get(Kind::Provider, "main").unwrap().unwrap()).spec;
    spec["type"] = "codex".into();
    let error = store
        .commit(&[put("provider", "main", spec.clone())], "t", "", false)
        .unwrap_err();
    assert_eq!(error.code, "secret_destination_changed");
    assert_eq!(error.fault.pointers, vec!["/keys/0/api-key"]);
    spec["keys"][0]["api-key"] = "fake-live-key".into();
    store.commit(&[put("provider", "main", spec)], "t", "", false).unwrap();
    assert_eq!(
        store.get(Kind::Provider, "main").unwrap().unwrap().spec["type"],
        "codex"
    );
}
