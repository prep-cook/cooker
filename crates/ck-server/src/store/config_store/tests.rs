use super::*;
use ck_utils::config_db::{SCHEMA, SCHEMA_VERSION, user_version};
use rusqlite::{TransactionBehavior, params};
use serde_json::json;

mod database;
mod encoding;
mod key_usage;
mod masking;
mod operation_resources;
mod ordered;
mod passkeys;
mod refused;
mod removed;
mod sensitive;

impl ConfigStore {
    fn commit(&self, ops: &[Op], actor: &str, message: &str, dry_run: bool) -> Result<Committed, CommitError> {
        self.commit_if(ops, actor, message, dry_run, None)
    }

    fn head(&self) -> anyhow::Result<u64> {
        Ok(self.snapshot().0)
    }

    fn resources(&self) -> anyhow::Result<Vec<Resource>> {
        Ok(self.snapshot().1)
    }

    fn get(&self, kind: Kind, id: &str) -> anyhow::Result<Option<Resource>> {
        Ok(self.resources()?.into_iter().find(|r| r.kind == kind && r.id == id))
    }
}

fn put(kind: &str, id: &str, spec: Json) -> Op {
    Op::Put {
        kind: kind.into(),
        id: id.into(),
        spec,
        ord: None,
        description: None,
        if_rev: None,
        if_absent: false,
    }
}

fn provider(key: &str) -> Json {
    json!({"type": "claude", "base-url": "https://a.example.invalid", "keys": [{"api-key": key}]})
}

#[test]
fn a_commit_is_one_revision_and_an_invalid_one_changes_nothing() {
    let store = ConfigStore::memory();
    let first = store
        .commit(
            &[
                put("setting", "routing", json!({"strategy": "fill-first"})),
                put("provider", "main", provider("sk-1")),
            ],
            "test",
            "",
            false,
        )
        .unwrap();
    assert_eq!((first.rev, first.written, first.changes.len()), (1, true, 2));
    assert_eq!(first.config.routing.strategy, ck_config::routing::Strategy::FillFirst);
    // The second op fails validation: neither is applied.
    let err = store
        .commit(
            &[
                put("setting", "routing", json!({"strategy": "round-robin"})),
                put("setting", "routing2", json!({})),
            ],
            "test",
            "",
            false,
        )
        .unwrap_err();
    assert_eq!(err.status, 422);
    assert_eq!(store.head().unwrap(), 1);
    assert_eq!(
        store.load().unwrap().config.routing.strategy,
        ck_config::routing::Strategy::FillFirst
    );
    // Writing the same content again makes no revision.
    let same = store
        .commit(
            &[put("setting", "routing", json!({"strategy": "fill-first"}))],
            "test",
            "",
            false,
        )
        .unwrap();
    assert_eq!((same.rev, same.written), (1, false));
}

#[test]
fn preconditions_are_per_resource() {
    let store = ConfigStore::memory();
    store
        .commit(
            &[
                put("provider", "a", provider("sk-a")),
                put("provider", "b", provider("sk-b")),
            ],
            "t",
            "",
            false,
        )
        .unwrap();
    let a = store.get(Kind::Provider, "a").unwrap().unwrap();
    // Another writer changes b; a write to a that read a before still succeeds.
    store
        .commit(&[put("provider", "b", provider("sk-b2"))], "t", "", false)
        .unwrap();
    let ok = Op::Patch {
        kind: "provider".into(),
        id: "a".into(),
        patch: json!({"prefix": "team"}),
        if_rev: Some(a.rev),
    };
    store.commit(std::slice::from_ref(&ok), "t", "", false).unwrap();
    // The same precondition is now stale.
    assert_eq!(store.commit(&[ok], "t", "", false).unwrap_err().status, 412);
    let exists = Op::Put {
        kind: "provider".into(),
        id: "a".into(),
        spec: provider("sk"),
        ord: None,
        description: None,
        if_rev: None,
        if_absent: true,
    };
    assert_eq!(store.commit(&[exists], "t", "", false).unwrap_err().status, 412);
}

#[test]
fn a_deleted_key_leaves_no_trace_in_the_files() {
    let dir = std::env::temp_dir().join(format!("cooker-config-store-{}", uuid::Uuid::new_v4()));
    let path = dir.join("cooker.db");
    let store = crate::testing::config_store(&path).unwrap();
    let secret = "sk-forget-me-0123456789";
    store
        .commit(&[put("provider", "main", provider(secret))], "t", "", false)
        .unwrap();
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
    drop(store);
    let bytes = std::fs::read(&path).unwrap();
    assert!(
        !bytes.windows(secret.len()).any(|w| w == secret.as_bytes()),
        "published snapshot keeps the key"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_path_set_keeps_ids_and_checks_what_was_read() {
    let store = ConfigStore::memory();
    store
        .commit(
            &[
                put("provider", "main", provider("sk-1")),
                put("client-key", "laptop", json!({"key": "ck"})),
            ],
            "t",
            "",
            false,
        )
        .unwrap();
    let doc = resources::document_for_read(&store.resources().unwrap());
    let mut list = doc["api-keys"]["claude"].clone();
    list[0]["prefix"] = "team".into();
    let set = Op::Set {
        path: "api-keys/claude".into(),
        value: list,
        expect: Some(doc["api-keys"]["claude"].clone()),
    };
    store.commit(std::slice::from_ref(&set), "t", "", false).unwrap();
    let main = store.get(Kind::Provider, "main").unwrap().unwrap();
    assert_eq!(main.spec["prefix"], "team");
    assert!(main.spec.get("@id").is_none());
    // The same expectation no longer holds.
    assert_eq!(store.commit(&[set], "t", "", false).unwrap_err().status, 412);
    // An absent value matches an expected empty one.
    let first = Op::Set {
        path: "routing/strategy".into(),
        value: json!("fill-first"),
        expect: Some(Json::Null),
    };
    store.commit(&[first], "t", "", false).unwrap();
    assert_eq!(
        store.load().unwrap().config.routing.strategy,
        ck_config::routing::Strategy::FillFirst
    );
}

#[test]
fn moves_reorder_list_entries() {
    let store = ConfigStore::memory();
    let keys = ["a", "b", "c"].map(|k| put("client-key", k, json!({ "key": format!("ck-{k}") })));
    store.commit(&keys, "t", "", false).unwrap();
    let mv = Op::Move {
        kind: "client-key".into(),
        id: "c".into(),
        before: Some("a".into()),
        after: None,
        if_rev: None,
    };
    let done = store.commit(&[mv], "t", "", false).unwrap();
    let keys: Vec<_> = done.config.client_keys.iter().map(|k| k.key.as_str()).collect();
    assert_eq!(keys, ["ck-c", "ck-a", "ck-b"]);
}

#[test]
fn owner_mutations_publish_current_memory_without_reloading() {
    let dir = std::env::temp_dir().join(format!("cooker-config-owner-{}", uuid::Uuid::new_v4()));
    let server = std::sync::Arc::new(crate::testing::config_store(&dir.join("cooker.db")).unwrap());
    server
        .commit(&[put("setting", "routing", json!({}))], "t", "", false)
        .unwrap();
    let retained = server.load().unwrap();
    let adapter = server.clone();
    adapter
        .commit(
            &[put("setting", "routing", json!({"strategy": "fill-first"}))],
            "adapter",
            "",
            false,
        )
        .unwrap();
    assert_eq!(server.load().unwrap().rev, 2);
    assert_eq!(retained.rev, 1);
    assert_eq!(retained.resources[0].spec, json!({}));
    assert_eq!(server.load().unwrap().resources[0].spec["strategy"], "fill-first");
    drop((adapter, server));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn an_empty_first_import_is_durable_initialization() {
    let store = ConfigStore::memory();
    assert!(store.is_empty());
    let first = store.import_yaml("", "test", "empty import").unwrap();
    assert_eq!((first.rev, first.written), (1, true));
    assert!(!store.is_empty());
    assert_eq!(store.import_yaml("", "test", "").unwrap().rev, 1);
    assert!(!store.import_yaml("", "test", "").unwrap().written);
}

#[test]
fn collection_and_resource_preconditions_are_checked_inside_the_write() {
    let store = ConfigStore::memory();
    assert_eq!(
        store
            .replace_if(vec![], "t", "", false, Some(Precondition::Exists))
            .unwrap_err()
            .status,
        412
    );
    let first = store
        .commit(&[put("setting", "routing", json!({}))], "t", "", false)
        .unwrap();
    assert_eq!(first.resources[0].rev, 1);
    assert_eq!(first.resources[0].created_rev, 1);
    store
        .commit(
            &[put("setting", "routing", json!({"strategy":"fill-first"}))],
            "t",
            "",
            false,
        )
        .unwrap();
    assert_eq!(
        store
            .replace_if(first.resources, "t", "", false, Some(Precondition::Revision(1)))
            .unwrap_err()
            .status,
        412
    );
    let check = Op::Check {
        kind: "setting".into(),
        id: "routing".into(),
        revisions: Some(vec![1]),
    };
    assert_eq!(store.commit(&[check], "t", "", false).unwrap_err().status, 412);
    let missing = Op::Check {
        kind: "setting".into(),
        id: "missing".into(),
        revisions: None,
    };
    assert_eq!(store.commit(&[missing], "t", "", false).unwrap_err().status, 412);
    let then = store.head().unwrap();
    let done = store
        .commit_if(
            &[put("setting", "server", json!({"port":9001}))],
            "t",
            "",
            false,
            Some(Precondition::AnyRevision(vec![1, then])),
        )
        .unwrap();
    assert!(
        done.resources
            .iter()
            .find(|r| r.id == "server")
            .is_some_and(|r| r.rev == done.rev && r.created_rev == done.rev)
    );
}

#[test]
fn public_digests_do_not_fingerprint_secrets() {
    let store = ConfigStore::memory();
    let first = store
        .commit(&[put("provider", "main", provider("short"))], "t", "", false)
        .unwrap();
    let second = store.commit(&[
        Op::Patch {kind:"provider".into(),id:"main".into(),patch:json!({"keys":[{"@id":first.resources.iter().find(|r| r.kind == Kind::Provider).unwrap().spec["keys"][0]["@id"],"api-key":"another-secret"}]}),if_rev:None}
    ], "t", "", false).unwrap();
    assert_eq!(first.digest, second.digest);
    assert_eq!(store.load().unwrap().digest, second.digest);
    let history = serde_json::to_string(&store.revision(2).unwrap().unwrap().1).unwrap();
    for secret in ["short", "another-secret"] {
        assert!(!history.contains(secret));
    }
}

#[test]
fn snapshot_revision_and_rows_never_cross_owner_commits() {
    let dir = std::env::temp_dir().join(format!("cooker-config-snapshot-{}", uuid::Uuid::new_v4()));
    let path = dir.join("cooker.db");
    let store = Arc::new(crate::testing::config_store(&path).unwrap());
    store
        .commit(&[put("setting", "server", json!({"port":9000}))], "t", "", false)
        .unwrap();
    let writer_path = path.clone();
    let owner = store.clone();
    let writer = std::thread::spawn(move || {
        assert!(crate::testing::config_store(&writer_path).is_err());
        let writer = owner;
        for port in 9001..9020 {
            writer
                .commit(&[put("setting", "server", json!({"port":port}))], "t", "", false)
                .unwrap();
        }
    });
    for _ in 0..100 {
        let (rev, resources) = store.snapshot();
        assert_eq!(resources.len(), 1);
        assert_eq!(resources[0].rev, rev);
        let loaded = store.load().unwrap();
        assert_eq!(loaded.resources[0].rev, loaded.rev);
    }
    writer.join().unwrap();
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn limits_reject_oversized_states_and_operation_batches_atomically() {
    let store = ConfigStore::memory();
    let ops = vec![put("setting", "routing", json!({})); 1001];
    assert_eq!(store.commit(&ops, "t", "", false).unwrap_err().status, 422);
    let resources = (0..=resources::MAX_RESOURCES)
        .map(|i| Resource::new(Kind::ClientKey, format!("key-{i}"), i as i64, json!({"key":"x"})))
        .collect();
    assert_eq!(store.replace(resources, "t", "", false).unwrap_err().status, 422);
    assert_eq!(store.head().unwrap(), 0);
}

#[test]
fn online_backup_is_consistent_and_never_overwrites_a_path() {
    let dir = std::env::temp_dir().join(format!("cooker-config-backup-{}", uuid::Uuid::new_v4()));
    let store = crate::testing::config_store(&dir.join("cooker.db")).unwrap();
    store.import_yaml("server: {port: 9001}\n", "t", "").unwrap();
    let destination = dir.join("backup.db");
    store.backup(&destination).unwrap();
    assert!(store.backup(&destination).is_err());
    assert!(store.backup(store.path().unwrap()).is_err());
    let names = std::fs::read_dir(&dir).unwrap();
    let left: Vec<_> = names
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name.to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    let backup = crate::testing::config_store(&destination).unwrap();
    assert_eq!(backup.load().unwrap().config.port, 9001);
    drop(backup);
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn versioned_exports_preserve_scope_with_explicit_secret_access() {
    let store = ConfigStore::memory();
    store
        .import_yaml("upstream:\n  codex:\n    disable-codex-cloaking: true\n", "t", "")
        .unwrap();
    let loaded = store.load().unwrap();
    let private = resources::export_json(loaded.rev, &loaded.resources, true).to_string();
    let copy = ConfigStore::memory();
    copy.replace(resources::import_json(&private).unwrap(), "t", "", false)
        .unwrap();
    let again = copy.load().unwrap();
    assert_eq!(again.config.oauth_only, loaded.config.oauth_only);
    let safe = resources::export_json(loaded.rev, &loaded.resources, false).to_string();
    let restored = store
        .replace(resources::import_json(&safe).unwrap(), "t", "", false)
        .unwrap();
    assert!(!restored.written);
    let mut malformed: Json = serde_json::from_str(&private).unwrap();
    malformed.as_object_mut().unwrap().remove("revision");
    assert!(resources::import_json(&malformed.to_string()).is_err());
    malformed["revision"] = json!(1);
    malformed["unknown"] = json!(true);
    assert!(resources::import_json(&malformed.to_string()).is_err());
}

#[test]
fn credential_like_resource_ids_survive_effective_reads_and_unrelated_sets() {
    let store = ConfigStore::memory();
    let id = "client:alice@example.com";
    store
        .commit(
            &[
                put("client-key", id, json!({"key":"fake-client-key"})),
                put(
                    "setting",
                    "requests",
                    json!({"proxy-url":"http://user:password@example.invalid"}),
                ),
            ],
            "t",
            "",
            false,
        )
        .unwrap();
    let shown = resources::document_for_read(&store.resources().unwrap());
    assert_eq!(shown["access"]["api-keys"][0]["@id"], id);
    assert_eq!(shown["access"]["api-keys"][0]["key"], resources::SECRET);
    assert_eq!(shown["requests"]["proxy-url"], "http://user:$secret@example.invalid");
    store
        .commit(
            &[Op::Set {
                path: "server/port".into(),
                value: json!(8443),
                expect: None,
            }],
            "t",
            "",
            false,
        )
        .unwrap();
    assert_eq!(
        store.get(Kind::ClientKey, id).unwrap().unwrap().spec["key"],
        "fake-client-key"
    );
}

#[test]
fn schema_failures_carry_resource_relative_pointers() {
    let store = ConfigStore::memory();
    for (op, resource, pointer) in [
        (
            put(
                "setting",
                "observability",
                json!({"logs":{"debug":["submitted-private-value"]}}),
            ),
            "setting/observability",
            "/logs/debug",
        ),
        (
            put(
                "provider",
                "main",
                json!({"type":"claude","keys":[{"api-key":"fake", "models":false}]}),
            ),
            "provider/main",
            "/keys/0/models",
        ),
        (
            put("setting", "observability", json!({"unknown/~field":false})),
            "setting/observability",
            "/unknown~1~0field",
        ),
    ] {
        let error = store.commit(&[op], "t", "", false).unwrap_err();
        assert_eq!(error.status, 422);
        assert_eq!(error.fault.resource.as_deref(), Some(resource));
        assert_eq!(error.fault.pointer.as_deref(), Some(pointer));
        assert!(!error.fault.message.contains("submitted-private-value"));
    }
}

/// The provider is stored, so the fault is the model's; the setting alone would miss both.
#[test]
fn a_load_balancer_target_without_its_model_says_so() {
    let store = ConfigStore::memory();
    let up = json!({"type": "openai-compatibility", "name": "up", "base-url": "https://up.example.invalid/v1",
        "keys": [{"api-key": "sk-up"}], "models": [{"name": "real"}]});
    store.commit(&[put("provider", "up", up)], "test", "", false).unwrap();
    let balancer = |target: &str| {
        let spec = json!([{"name": "fast", "targets": [target]}]);
        store.commit(&[put("setting", "load-balancers", spec)], "test", "", true)
    };
    balancer("up/real").unwrap();
    let error = balancer("up/nope").unwrap_err();
    assert_eq!(error.status, 422);
    assert!(error.fault.message.contains("\"up\" has no model \"nope\""), "{error}");
    assert_eq!(error.fault.resource.as_deref(), Some("setting/load-balancers"));
    assert_eq!(error.fault.pointer.as_deref(), Some("/0/targets/0"));
}

#[test]
fn debug_output_holds_no_secret() {
    let spec = serde_json::json!({"key": "SEKRET"});
    let table: [Box<dyn std::fmt::Debug>; 3] = [
        Box::new(Op::Patch {
            kind: "client-key".into(),
            id: "k".into(),
            patch: spec.clone(),
            if_rev: None,
        }),
        Box::new(Op::Set {
            path: "management".into(),
            value: spec.clone(),
            expect: Some(spec.clone()),
        }),
        Box::new(Change {
            kind: Kind::Provider,
            id: "p".into(),
            before: Some(spec.clone()),
            after: Some(spec),
        }),
    ];
    for item in table {
        let text = format!("{item:?}");
        assert!(!text.contains("SEKRET"), "{text}");
    }
}

#[test]
fn debug_output_keeps_revisions_and_order() {
    let check = Op::Check {
        kind: "client-key".into(),
        id: "k".into(),
        revisions: Some(vec![7]),
    };
    let moved = Op::Move {
        kind: "client-key".into(),
        id: "k".into(),
        before: Some("first".into()),
        after: None,
        if_rev: Some(9),
    };
    let text = format!("{check:?} {moved:?}");
    assert!(
        text.contains('7') && text.contains("first") && text.contains('9'),
        "{text}"
    );
}
