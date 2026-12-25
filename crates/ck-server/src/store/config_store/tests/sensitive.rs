//! A configuration that held a secret in a plain text before such text was refused.
use super::*;

/// Made-up values, assembled so that no source file holds one.
fn planted(part: &str) -> String {
    format!("sk-{}", part.repeat(4))
}

/// A database whose first revision holds `text` as the description, name and message.
fn store_with(path: &Path, text: &str) -> ConfigStore {
    let store = crate::testing::config_store(path).unwrap();
    let mut spec = provider("key");
    spec["name"] = "old".into();
    store
        .commit(&[put("provider", "main", spec)], "test", "", false)
        .unwrap();
    drop(store);
    let conn = Connection::open(path).unwrap();
    for sql in [
        "UPDATE resource SET description = ?1, spec = json_set(spec, '$.name', ?1)",
        "UPDATE change SET after = json_set(after, '$.description', ?1, '$.spec.name', ?1)",
        "UPDATE revision SET message = ?1",
    ] {
        assert_eq!(conn.execute(sql, [text]).unwrap(), 1, "{sql}");
    }
    drop(conn);
    crate::testing::config_store(path).unwrap()
}

fn described(description: &str) -> Op {
    let mut op = put("provider", "main", provider("key"));
    if let Op::Put {
        spec, description: d, ..
    } = &mut op
    {
        spec["name"] = "clean".into();
        *d = Some(description.to_owned());
    }
    op
}

fn holds(store: &ConfigStore, text: &str) -> bool {
    let main = store.get(Kind::Provider, "main").unwrap().unwrap();
    main.description == text && main.spec["name"] == text
}

fn export(store: &ConfigStore, secrets: bool) -> Vec<Resource> {
    let document = resources::export_json(store.head().unwrap(), &store.resources().unwrap(), secrets);
    resources::import_json(&document.to_string()).unwrap()
}

#[test]
fn stored_text_starts_edits_backs_up_restores_and_imports() {
    let dir = std::env::temp_dir().join(format!("cooker-config-sensitive-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let text = planted("0a1b2c3d");
    let store = store_with(&dir.join("cooker.db"), &text);
    assert!(store.load().is_ok() && holds(&store, &text));
    store.backup(&dir.join("backup.db")).unwrap();
    let copy = crate::testing::config_store(&dir.join("backup.db")).unwrap();
    assert!(copy.load().is_ok() && holds(&copy, &text));
    // Editing another field, and importing the store's own export.
    let models = Op::Patch {
        kind: "provider".into(),
        id: "main".into(),
        patch: json!({"models": [{"name": "m"}]}),
        if_rev: None,
    };
    assert!(store.commit(&[models], "test", "edit", false).unwrap().written);
    let own = export(&store, false);
    assert!(!store.replace(own.clone(), "test", "import", false).unwrap().written);
    assert!(holds(&store, &text));
    // Once it is gone, history still restores it, and so does the older export.
    store.commit(&[described("clean")], "test", "clean", false).unwrap();
    assert!(!holds(&store, &text));
    let then = store.state_at(1).unwrap();
    assert!(
        store
            .replace(then, "test", "restore revision 1", false)
            .unwrap()
            .written
    );
    assert!(holds(&store, &text));
    store.commit(&[described("clean")], "test", "clean", false).unwrap();
    assert!(store.replace(own, "test", "import", false).unwrap().written);
    assert!(holds(&store, &text));
    drop((store, copy));
    std::fs::remove_dir_all(dir).unwrap();
}

/// History and export keep such a name only as `$secret`: the configuration holds it.
#[test]
fn a_name_that_history_masks_does_not_lock_the_configuration() {
    let dir = std::env::temp_dir().join(format!("cooker-config-sensitive-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("cooker.db");
    let text = format!("ops@example.invalid: {}", planted("0a1b2c3d"));
    drop(store_with(&path, &text));
    let conn = Connection::open(&path).unwrap();
    let sql = "UPDATE change SET after = json_set(after, '$.description', '', '$.spec.name', '$secret')";
    assert_eq!(conn.execute(sql, []).unwrap(), 1);
    drop(conn);
    let store = crate::testing::config_store(&path).unwrap();
    let edit = Op::Patch {
        kind: "provider".into(),
        id: "main".into(),
        patch: json!({"models": [{"name": "m"}]}),
        if_rev: None,
    };
    assert!(store.commit(&[edit], "test", "edit", false).unwrap().written);
    let main = || store.get(Kind::Provider, "main").unwrap().unwrap();
    assert_eq!(
        export(&store, false).iter().find(|r| r.id == "main").unwrap().spec["name"],
        "$secret"
    );
    let own = export(&store, false);
    assert!(!store.replace(own, "test", "import", false).unwrap().written);
    assert_eq!(main().spec["name"], text);
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn text_that_is_new_to_the_database_is_refused() {
    let dir = std::env::temp_dir().join(format!("cooker-config-sensitive-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let text = planted("0a1b2c3d");
    let store = store_with(&dir.join("cooker.db"), &text);
    let head = store.head().unwrap();
    let refused = |result: Result<Committed, CommitError>, pointer: &str, secret: &str| {
        let error = result.unwrap_err();
        assert_eq!((error.status, error.code), (400, "sensitive_value"));
        assert_eq!(error.fault.pointer.as_deref(), Some(pointer));
        assert!(error.to_string().contains(pointer) && !error.to_string().contains(secret));
    };
    let other = planted("d3c2b1a0");
    refused(
        store.commit(&[described(&other)], "test", "", false),
        "/description",
        &other,
    );
    // A refused id shows as the kind, in the error and on a terminal.
    let named = store.commit(&[put("provider", &other, provider("key"))], "test", "", false);
    assert_eq!(named.as_ref().unwrap_err().fault.resource.as_deref(), Some("provider"));
    refused(named, "/id", &other);
    // A message is written anew each time, whatever an older one says.
    refused(
        store.commit(&[described("clean")], "test", &text, false),
        "/message",
        &text,
    );
    // A secret stored where secrets belong is still new to a plain text.
    let key = planted("5e6f7a8b");
    let keyed = put("client-key", "client", json!({"key": key}));
    assert!(store.commit(&[keyed], "test", "", false).unwrap().written);
    refused(
        store.commit(&[described(&key)], "test", "", false),
        "/description",
        &key,
    );
    assert_eq!(store.head().unwrap(), head + 1);
    // An export carried to another database brings text that is new there.
    refused(
        ConfigStore::memory().replace(export(&store, true), "test", "import", false),
        "/name",
        &text,
    );
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}
