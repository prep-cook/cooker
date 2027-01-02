//! Refused values in stored configuration and in new writes.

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

#[test]
fn a_multi_resource_write_reports_the_whole_config_error() {
    let store = ConfigStore::memory();
    let up = json!({"type": "openai-compatibility", "name": "up", "base-url": "https://up.example.invalid/v1",
        "keys": [{"api-key": "sk-up"}], "models": [{"name": "real"}]});
    let router = json!({"name": "smart", "judge": "up/real"});
    store
        .commit(
            &[put("provider", "up", up), put("router", "smart", router)],
            "test",
            "",
            false,
        )
        .unwrap();
    let balancer = |name| json!({"name": name, "targets": ["up/real"]});
    for (spec, message, resource, pointer) in [
        (
            json!([balancer("fast"), balancer("Fast")]),
            "load-balancers[1].name \"Fast\" is used by another load-balancer",
            Some("setting/load-balancers"),
            Some("/1/name"),
        ),
        (
            json!([balancer("smart")]),
            "load-balancers[0].name \"smart\" conflicts with model-routers[0].name",
            Some("setting/load-balancers"),
            Some("/0/name"),
        ),
    ] {
        let ops = [
            put("setting", "server", json!({"port": 9001})),
            put("setting", "load-balancers", spec),
        ];
        let error = store.commit(&ops, "test", "", false).unwrap_err();
        assert_eq!(error.status, 422);
        assert_eq!(error.fault.message, message);
        assert_eq!(error.fault.resource.as_deref(), resource);
        assert_eq!(error.fault.pointer.as_deref(), pointer);
    }
}

#[test]
fn invalid_payload_rules_are_rejected_before_config_publication() {
    let store = ConfigStore::memory();
    let models = json!([{"name":"*"}]);
    for (payload, pointer) in [
        (
            json!({"override-raw":[{"models":models,"params":{"a/~b":"private-invalid-json","ok":42}}]}),
            "/payload/override-raw/0/params/a~1~0b",
        ),
        (
            json!({"filter":[{"models":models,"params":["@reverse"]}]}),
            "/payload/filter/0/params/0",
        ),
        (
            json!({"default":[{"models":[{"name":"*","match":[{"[@/x~]":true}]}],"params":{"ok":42}}]}),
            "/payload/default/0/models/0/match/0/[@~1x~0]",
        ),
    ] {
        let op = put("setting", "requests", json!({"payload":payload}));
        let error = store.commit(&[op], "test", "", false).unwrap_err();
        assert_eq!(error.status, 422);
        assert_eq!(error.fault.resource.as_deref(), Some("setting/requests"));
        assert_eq!(error.fault.pointer.as_deref(), Some(pointer));
        assert!(!error.fault.message.contains("private-invalid-json"));
        assert_eq!(store.snapshot().0, 0);
    }

    for path in [
        "@this:{}",
        "[a].#(k==1)#.x",
        "{a}",
        "a|!true",
        "a|..#",
        "a.#(k==1)|@reverse",
        "a.#(@keys)",
        "a.#[k==1]",
        "a|#(k==1)",
        "a(|@reverse",
        "a.#([k])",
    ] {
        let op = put(
            "setting",
            "requests",
            json!({"payload":{"override":[
                {"models":[{"name":"*","not-exist":[path]}],"params":{"ok":true}}
            ]}}),
        );
        let error = store.commit(&[op], "test", "", false).unwrap_err();
        assert_eq!(error.status, 422, "{path}");
        assert_eq!(error.fault.resource.as_deref(), Some("setting/requests"), "{path}");
        assert_eq!(
            error.fault.pointer.as_deref(),
            Some("/payload/override/0/models/0/not-exist/0"),
            "{path}"
        );
        assert_eq!(store.snapshot().0, 0);
    }

    let op = put(
        "setting",
        "requests",
        json!({"payload":{"override-raw":[
            {"models":models,"params":{"ok":42,"obj":{"flag":true}}}
        ]}}),
    );
    store.commit(&[op], "test", "", false).unwrap();
    assert_eq!(store.load().unwrap().rev, 1);
}

#[test]
fn invalid_payload_rules_are_rejected_at_config_load() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.db");
    let store = ConfigStore::open(&path).unwrap();
    let op = put("setting", "requests", json!({"proxy-url": "direct"}));
    store.commit(&[op], "test", "", false).unwrap();
    drop(store);
    rewrite(
        &path,
        "requests",
        json!({"payload":{"override":[
            {"models":[{"name":"*"}],"params":{"[@reverse]":true}}
        ]}}),
    );
    let fault = ConfigStore::open(&path).unwrap().load().err().unwrap();
    assert_eq!(fault.resource.as_deref(), Some("setting/requests"));
    assert_eq!(fault.pointer.as_deref(), Some("/payload/override/0/params/[@reverse]"));
}

#[test]
fn tls_requires_both_paths_before_commit() {
    let store = ConfigStore::memory();
    store.import_yaml("server: {port: 8700}", "test", "").unwrap();
    let before = store.snapshot();
    let patch = Op::Patch {
        kind: "setting".into(),
        id: "server".into(),
        patch: json!({"tls":{"enable":true}}),
        if_rev: None,
    };
    let spec = json!({"tls":{"enable":true,"key":"k.pem"}});
    let server = Resource::new(Kind::Setting, "server", 0, spec.clone());
    for result in [
        store.commit(&[patch], "test", "", false),
        store.commit(
            &[put("setting", "routing", json!({})), put("setting", "server", spec)],
            "test",
            "",
            false,
        ),
        store.replace(vec![server], "test", "", false),
        store.import_yaml("server: {tls: {enable: true}}", "test", ""),
    ] {
        let error = result.expect_err("refused before publication");
        assert_eq!(error.fault.resource.as_deref(), Some("setting/server"));
        assert_eq!(error.fault.pointer.as_deref(), Some("/tls/cert"));
        assert_eq!(store.snapshot(), before);
    }
}
