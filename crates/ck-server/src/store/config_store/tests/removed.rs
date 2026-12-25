//! Refusal of removed and unsupported kinds and settings.

use super::*;

#[test]
fn unsupported_database_kinds_are_rejected_before_bootstrap() {
    let dir = std::env::temp_dir().join(format!("cooker-config-unsupported-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let original = dir.join("original.db");
    let store = crate::testing::config_store(&original).unwrap();
    store.import_yaml("", "t", "").unwrap();
    let bytes = std::fs::read(&original).unwrap();
    for (name, sql) in [
        (
            "resource",
            "INSERT INTO resource(kind,id,spec,rev,created_rev) VALUES ('future','x','{}',1,1)",
        ),
        (
            "history",
            "INSERT INTO change(rev,kind,id,after) VALUES (1,'future','x','{\"ord\":0,\"spec\":{}}')",
        ),
    ] {
        let path = dir.join(format!("{name}.db"));
        std::fs::write(&path, &bytes).unwrap();
        let conn = Connection::open(&path).unwrap();
        conn.execute(sql, []).unwrap();
        drop(conn);
        let unsupported = std::fs::read(&path).unwrap();
        assert!(
            crate::testing::config_store(&path).is_err(),
            "unsupported {name} was admitted"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            unsupported,
            "failed bootstrap changed the input artifact"
        );
    }
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Decision 2: a database holding a kind this build removed (plugins) is refused as a
/// whole, whether the row is current or only in history, and the refusal names the kind.
#[test]
fn a_removed_resource_kind_refuses_the_database_and_a_clean_one_reopens() {
    let dir = std::env::temp_dir().join(format!("cooker-config-removed-kind-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let clean = dir.join("clean.db");
    let store = crate::testing::config_store(&clean).unwrap();
    store
        .commit(&[put("provider", "main", provider("sk-kept"))], "t", "", false)
        .unwrap();
    let (rev, rows) = store.snapshot().unwrap();
    let before = resources::export_json(rev, &rows, false);
    drop(store);
    let reopened = crate::testing::config_store(&clean).unwrap();
    let (reopened_rev, reopened_rows) = reopened.snapshot().unwrap();
    assert_eq!(reopened_rev, rev);
    assert_eq!(resources::export_json(reopened_rev, &reopened_rows, false), before);
    assert!(reopened.revision(rev).unwrap().is_some());
    drop(reopened);

    let plugin = json!({"ord": 0, "spec": {"enabled": true}}).to_string();
    for (name, sql) in [
        (
            "current.db",
            format!(
                "INSERT INTO revision VALUES ({next},'then','t','','');
                 INSERT INTO change VALUES ({next},'plugin','demo',NULL,'{plugin}');
                 INSERT INTO resource VALUES ('plugin','demo',0,'{{\"enabled\":true}}','',{next},{next});",
                next = rev + 1
            ),
        ),
        (
            "history.db",
            format!(
                "INSERT INTO revision VALUES ({next},'then','t','','');
                 INSERT INTO change VALUES ({next},'plugin','demo','{plugin}',NULL);",
                next = rev + 1
            ),
        ),
    ] {
        let path = dir.join(name);
        std::fs::copy(&clean, &path).unwrap();
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(&sql).unwrap();
        drop(conn);
        let error = crate::testing::config_store(&path).err().expect(name);
        assert!(
            error.to_string().contains(
                "unknown stored resource kind \"plugin\"; this build cannot open the database, start from a new one"
            ),
            "{name}: {error:#}"
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// The removed Home settings (the `home` section and the credential settings), the
/// removed `plugins` section and the removed request keepalive and bootstrap-retry settings
/// are unknown keys: YAML import and management writes refuse
/// them in every spelling and publish no revision.
#[test]
fn removed_home_settings_are_rejected_without_a_revision() {
    let store = ConfigStore::memory();
    store.import_yaml("server: {port: 9001}\n", "t", "").unwrap();
    let head = store.head().unwrap();
    for yaml in [
        "credentials: {concurrency: {max-limit: 5}}",
        "credentials: {in-flight: {max-details: 9}}",
        "credentials: {concurrency: {}}",
        "credentials: {in-flight: null}",
        "credential-concurrency: {max-limit: 5}",
        "credential-in-flight: {max-details: 9}",
        "credential-concurrency: {}",
        "credential-in-flight: null",
        "home: {enabled: true}",
        "home: {enabled: false}",
        "home: {}",
        "home: null",
        "plugins: {auth-revision: 10}",
        "plugins: {auth-revision: null}",
        "plugins: {enabled: true}",
        "plugins: {configs: {acme: {enabled: true, ratio: 1.5}}}",
        "requests: {nonstream-keepalive-interval: 3}",
        "requests: {streaming: {bootstrap-retries: 2}}",
        "requests: {streaming: {keepalive-seconds: 3}}",
        "requests: {streaming: {send-keepalive-before-ft: true}}",
    ] {
        assert!(store.import_yaml(&format!("{yaml}\n"), "t", "").is_err(), "{yaml}");
        assert_eq!(store.head().unwrap(), head, "{yaml}");
    }
    // Decision 1: a `plugins:` section fails with the ordinary unknown-key error.
    let err = store.import_yaml("plugins: {enabled: true}\n", "t", "").unwrap_err();
    assert!(format!("{err:#}").contains("unknown setting config.plugins"), "{err:#}");
    for (setting, spec) in [
        ("credentials", json!({"concurrency": {"max-limit": 5}})),
        ("credentials", json!({"in-flight": {"max-details": 9}})),
        ("credentials", json!({"concurrency": {}})),
        ("credentials", json!({"in-flight": null})),
        ("home", json!({"enabled": true})),
        ("home", json!({})),
        ("plugins", json!({"auth-revision": 9})),
        ("plugins", json!({"configs": {"acme": {"enabled": true}}})),
    ] {
        assert!(
            store
                .commit(&[put("setting", setting, spec.clone())], "t", "", false)
                .is_err(),
            "{setting}: {spec}"
        );
        assert_eq!(store.head().unwrap(), head, "{setting}: {spec}");
    }
    for (path, value) in [
        ("home/enabled", json!(true)),
        ("home", json!({"enabled": true})),
        ("plugins/auth-revision", json!(9)),
        ("plugins/configs/acme/enabled", json!(true)),
    ] {
        let op = Op::Set {
            path: path.into(),
            value: value.clone(),
            expect: None,
        };
        assert!(store.commit(&[op], "t", "", false).is_err(), "{path}: {value}");
        assert_eq!(store.head().unwrap(), head, "{path}: {value}");
    }
}
