//! Committed views of the configuration: reads, history, restore and import.

use super::*;

#[tokio::test]
async fn committed_config_remains_readable_when_persistence_is_unavailable() {
    let f = Fixture::new("read-without-persistence", false).await;
    let (tag, committed) = f.export().await;

    // Fault at the fixture storage boundary: exclude all SQLite readers, not just
    // access to the published backup. The HTTP query must use accepted memory.
    let storage = crate::testing::database_connection(f.state.config_store());
    storage.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let response = f.request(wreq::Method::GET, "/admin/v0/config/export").send().await;
    storage.execute_batch("ROLLBACK").unwrap();
    drop(storage);

    let response = response.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = response.json::<Value>().await.unwrap();
    assert_eq!(status, 200, "committed reads must not depend on storage: {body}");
    assert_eq!(headers["etag"], tag);
    assert_eq!(body, committed);
}

#[tokio::test]
async fn resource_and_history_queries_keep_committed_identity_without_storage() {
    let f = Fixture::new("resource-history-memory", false).await;
    // Ordinals oppose the ids' alphabetical order, so the listing proves `ord`.
    for (id, ord) in [("a-later", 20), ("b-first", 10)] {
        let response = f
            .request(wreq::Method::PUT, &format!("/admin/v0/config/resources/provider/{id}"))
            .header("if-none-match", "*")
            .json(
                &json!({"ord": ord, "description": "retained description", "spec": {"type": "claude",
                "base-url": "http://127.0.0.1:1", "models": [{"name": "claude-sonnet-4-6", "alias": id}],
                "keys": [{"api-key": format!("sk-fake-{id}")}]}}),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
    }
    let revision = f.head();
    let original = f.state.config_store().state_at(revision).unwrap();
    let committed = f.state.config_store().snapshot().1;
    let paths = [
        "/admin/v0/config/resources/provider".to_owned(),
        "/admin/v0/config/resources/provider/b-first".to_owned(),
        "/admin/v0/config/revisions".to_owned(),
        format!("/admin/v0/config/revisions/{revision}"),
        "/admin/v0/config/effective".to_owned(),
    ];
    let mut expected = Vec::new();
    for path in &paths {
        let response = f.request(wreq::Method::GET, path).send().await.unwrap();
        assert_eq!(response.status(), 200, "{path}");
        expected.push(response.json::<Value>().await.unwrap());
    }
    let storage = crate::testing::database_connection(f.state.config_store());
    storage.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let mut actual = Vec::new();
    for path in &paths {
        let response = f.request(wreq::Method::GET, path).send().await.unwrap();
        actual.push((path, response.status(), response.json::<Value>().await.unwrap()));
    }
    let history = f.state.config_store().state_at(revision);
    storage.execute_batch("ROLLBACK").unwrap();
    for ((path, status, body), expected) in actual.into_iter().zip(expected) {
        assert_eq!(status, 200, "{path}: {body}");
        assert_eq!(body, expected, "{path}");
    }
    assert_eq!(history.unwrap(), original);
    let providers: Vec<_> = original.iter().filter(|r| r.kind == Kind::Provider).collect();
    assert_eq!(
        providers.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        ["b-first", "a-later"]
    );
    assert_eq!(providers[0].description, "retained description");
    let first = committed
        .iter()
        .find(|r| r.kind == Kind::Provider && r.id == "b-first")
        .unwrap();
    assert_eq!(
        first.spec["models"],
        json!([{"name": "claude-sonnet-4-6", "alias": "b-first"}])
    );
}

#[tokio::test]
async fn readers_keep_the_previous_complete_view_during_a_slow_mutation() {
    let f = Fixture::new("overlapping-save", false).await;
    let (tag, previous) = f.export().await;
    let retained = f.state.config_store().load().unwrap();
    let (entered, started) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let owner = f.state.clone();
    // The existing public edit callback is an explicit validation/effect port.
    // Hold the candidate there, not with a sleep or a private-state inspection.
    let writer = std::thread::spawn(move || {
        owner.config_store().edit("test", "slow candidate", |document| {
            document["routing"]["retry"]["request-retry"] = json!(9);
            let _ = entered.send(());
            wait.recv_timeout(Duration::from_secs(10))
                .map_err(|_| crate::store::config_store::CommitError::invalid("test release timed out"))?;
            Ok(())
        })
    });
    started.await.unwrap();
    let response = f.request(wreq::Method::GET, "/admin/v0/config/export").send().await;
    release.send(()).unwrap();
    let committed = writer.join().unwrap().unwrap();
    let response = response.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["etag"], tag);
    assert_eq!(response.json::<Value>().await.unwrap(), previous);
    let (new_tag, current) = f.export().await;
    assert_eq!(new_tag, format!("\"{}\"", committed.rev));
    assert_eq!(current["revision"], committed.rev);
    assert_eq!(
        f.state
            .config_store()
            .load()
            .unwrap()
            .config
            .routing
            .retry
            .request_retry,
        9
    );
    assert_eq!(retained.config.routing.retry.request_retry, 3);
    assert_eq!(retained.rev + 1, committed.rev);
    assert_ne!(new_tag, tag);
}

/// Saves a credential source and returns the path the running credential is read from.
async fn save_loaded_credential(f: &Fixture, name: &str, raw: &[u8]) -> std::path::PathBuf {
    let saved = f
        .request(wreq::Method::POST, "/admin/v0/credential-sources/batch")
        .json(&json!({"documents":[new_document(name, raw)]}))
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), 200);
    assert_eq!(download_credential(f, name).await, raw);
    let credential_path = f.rt.config().auth_dir.join(name);
    assert!(f.rt.store().snapshot().iter().any(|credential| matches!(
        &credential.source, ck_provider::credential::Source::File(path) if path == &credential_path
    )));
    credential_path
}

/// Changes the listening port, dry run first: both answers report the restart.
async fn preview_then_change_port(f: &Fixture, changed_port: u16, baseline: u64, startup_port: u16) {
    let response = f
        .write(
            wreq::Method::PATCH,
            "/admin/v0/config/resources/setting/server?dry_run=true",
        )
        .await
        .json(&json!({"port":changed_port}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(response.headers().get("etag").is_none());
    let body = response.json::<Value>().await.unwrap();
    assert_eq!(body["restart_required"], true);
    assert_eq!(body["written"], false);
    assert_eq!(body["revision"], baseline);
    assert_eq!(f.head(), baseline);
    assert_eq!(f.rt.config().port, startup_port);

    let response = f
        .write(wreq::Method::PATCH, "/admin/v0/config/resources/setting/server")
        .await
        .json(&json!({"port":changed_port}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.json::<Value>().await.unwrap();
    assert_eq!(body["restart_required"], true);
    assert_eq!(body["written"], true);
    assert_eq!(body["revision"], f.head());
    assert_eq!(f.rt.config().port, changed_port);
}

async fn delete_credential(f: &Fixture, name: &str, raw: &[u8]) {
    use sha2::Digest as _;
    let deleted = f
        .request(wreq::Method::POST, "/admin/v0/credential-sources/batch")
        .json(&json!({"deletions":[{"name":name,"if_match":format!("{:x}",sha2::Sha256::digest(raw))}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), 200);
    assert_eq!(
        f.request(wreq::Method::GET, &format!("/admin/v0/credentials/{name}/download"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
}

/// A copy of the database opens with the restored configuration and without the
/// revoked document.
fn assert_copy_holds_restored_config(f: &Fixture, name: &str, startup_port: u16) {
    let copy = f.dir.join("restored-config-only.db");
    std::fs::copy(f.state.config_store().path().unwrap(), &copy).unwrap();
    let restored = Arc::new(crate::testing::config_store(&copy).unwrap());
    let db = crate::store::credential_store::CredentialDb::initialize(restored.clone()).unwrap();
    assert!(db.read(&db.auth_dir().join(name)).unwrap().is_none());
    assert_eq!(restored.load().unwrap().config.port, startup_port);
    assert_eq!(restored.load().unwrap().config.routing.retry.request_retry, 8);
    drop(db);
    drop(restored);
}

#[tokio::test]
async fn successful_config_restore_reports_restart_without_restoring_revoked_credentials() {
    let f = Fixture::new("restore-domain-and-restart", false).await;
    let name = "revoked-before-config-restore.json";
    let raw = br#"{"type":"claude","disabled":true,"access_token":"fake-revoked-credential","opaque":{"keep":true}}"#;
    let credential_path = save_loaded_credential(&f, name, raw).await;

    let response = f
        .write(wreq::Method::PATCH, "/admin/v0/config/resources/setting/routing")
        .await
        .json(&json!({"retry":{"request-retry":8}}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.json::<Value>().await.unwrap();
    assert_eq!(body["restart_required"], false);
    assert_eq!(body["written"], true);
    let baseline = f.head();
    assert_eq!(body["revision"], baseline);
    let startup_port = f.rt.config().port;
    let changed_port = if startup_port == 8318 { 8319 } else { 8318 };

    preview_then_change_port(&f, changed_port, baseline, startup_port).await;

    delete_credential(&f, name, raw).await;
    let (current_tag, _) = f.export().await;
    let response = f
        .request(
            wreq::Method::POST,
            &format!("/admin/v0/config/revisions/{baseline}/restore"),
        )
        .header("if-match", current_tag)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.json::<Value>().await.unwrap();
    assert_eq!(body["written"], true);
    assert_eq!(body["dry_run"], false);
    assert_eq!(body["restart_required"], false);
    assert_eq!(body["revision"], f.head());
    assert_eq!(f.rt.config().port, startup_port);
    assert_eq!(f.rt.config().routing.retry.request_retry, 8);
    assert_eq!(
        f.request(wreq::Method::GET, &format!("/admin/v0/credentials/{name}/download"))
            .send()
            .await
            .unwrap()
            .status(),
        404,
        "configuration history resurrected a revoked document"
    );
    assert!(
        !f.rt.store().snapshot().iter().any(|credential| matches!(
            &credential.source, ck_provider::credential::Source::File(path) if path == &credential_path
        )),
        "configuration restore re-admitted the revoked credential"
    );
    assert_copy_holds_restored_config(&f, name, startup_port);
    f.rt.clone().finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn import_validates_the_complete_versioned_envelope_and_media_type() {
    let f = Fixture::new("export-format", false).await;
    let (tag, backup) = f.export().await;
    for (field, replacement, status, code) in [
        ("format", json!("other-config"), 422, "invalid_export"),
        ("version", json!(2), 422, "invalid_export"),
        ("version", json!("1"), 400, "invalid_body"),
        ("revision", json!(-1), 400, "invalid_body"),
        ("unexpected", json!("do-not-echo-this-secret"), 400, "invalid_body"),
    ] {
        let mut invalid = backup.clone();
        invalid[field] = replacement;
        let response = rejected(
            f.request(wreq::Method::POST, "/admin/v0/config/import")
                .header("if-match", &tag)
                .json(&invalid)
                .send()
                .await
                .unwrap(),
            status,
            code,
        )
        .await;
        assert!(!response.to_string().contains("do-not-echo-this-secret"));
    }
    for field in ["format", "version", "revision", "resources"] {
        let mut invalid = backup.clone();
        invalid.as_object_mut().unwrap().remove(field);
        rejected(
            f.request(wreq::Method::POST, "/admin/v0/config/import")
                .header("if-match", &tag)
                .json(&invalid)
                .send()
                .await
                .unwrap(),
            400,
            "invalid_body",
        )
        .await;
    }
    rejected(
        f.request(wreq::Method::POST, "/admin/v0/config/import")
            .header("if-match", &tag)
            .header("content-type", "application/json-not-really")
            .body(backup.to_string())
            .send()
            .await
            .unwrap(),
        415,
        "unsupported_media_type",
    )
    .await;
    let response = f
        .request(wreq::Method::POST, "/admin/v0/config/import?dry_run=true")
        .header("if-match", &tag)
        .header("content-type", "Application/JSON; charset=utf-8")
        .body(backup.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(f.head(), backup["revision"].as_u64().unwrap());
}

#[tokio::test]
async fn committed_configuration_reaches_access_and_runtime_and_credential_commits_do_not() {
    let f = Fixture::new("consumers", false).await;
    // Exercise the mounted client-auth gate without making an upstream call. A valid key
    // reaches inference's invalid-input response; an unknown key must be refused earlier.
    let client = |key: &'static str| {
        f.client
            .post(format!("{}/v1/chat/completions", f.base))
            .bearer_auth(key)
            .json(&json!({}))
            .send()
    };
    assert_eq!(client("client-http-test-secret").await.unwrap().status(), 400);
    assert_eq!(client("consumer-new-client-key").await.unwrap().status(), 401);
    let response = f
        .write(wreq::Method::POST, "/admin/v0/config/apply")
        .await
        .json(&json!({"ops": [
            {"op": "put", "kind": "client-key", "id": "consumer-new", "spec": {"key": "consumer-new-client-key"}, "if_absent": true},
            {"op": "patch", "kind": "setting", "id": "routing", "patch": {"retry": {"request-retry": 7}}},
        ]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let published: u64 = response.headers()["x-ck-published-revision"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    let revision = response.json::<Value>().await.unwrap()["revision"].as_u64().unwrap();
    assert_eq!(published, revision, "success follows runtime publication");
    // Access and the runtime view observe the committed version, not a later reload.
    assert_eq!(client("consumer-new-client-key").await.unwrap().status(), 400);
    assert_eq!(f.rt.config().routing.retry.request_retry, 7);
    let before = f.rt.config();
    let mut watch = f.rt.subscribe_config();
    // A credential commit is a different domain: no configuration view is reinstalled.
    let response = f
        .request(wreq::Method::POST, "/admin/v0/credential-sources/batch")
        .json(&json!({"documents": [new_document("consumer.json", br#"{"type":"claude","access_token":"consumer-at"}"#)]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(Arc::ptr_eq(&before, &f.rt.config()));
    assert!(watch.try_next().is_none());
    assert_eq!(f.head(), revision);
}

#[tokio::test]
async fn concurrent_write_responses_keep_the_committed_resource_and_revision_snapshot() {
    let f = Fixture::new("response-snapshot", false).await;
    let responses = futures_util::future::join_all((0..24).map(|i| {
        // Each writer creates its own key: one resource revision conditions one write.
        let request = f
            .request(
                wreq::Method::PUT,
                &format!("/admin/v0/config/resources/client-key/racing-{i}"),
            )
            .timeout(Duration::from_secs(60))
            .header("if-none-match", "*")
            .json(&json!({"spec": {"key": format!("racing-test-secret-{i}")}, "description": format!("writer-{i}")}));
        async move {
            let response = request.send().await.unwrap();
            assert_eq!(response.status(), 200);
            let revision = response.headers()["x-ck-revision"]
                .to_str()
                .unwrap()
                .parse::<u64>()
                .unwrap();
            let tag = response.headers()["etag"].to_str().unwrap().to_owned();
            let body = response.json::<Value>().await.unwrap();
            assert_eq!(body["revision"], revision);
            assert_eq!(body["resource"]["rev"], revision);
            assert_eq!(body["resource"]["description"], format!("writer-{i}"));
            assert_eq!(body["resource"]["spec"]["key"], "$secret");
            assert_eq!(tag, format!("\"{revision}\""));
            revision
        }
    }))
    .await;
    let mut revisions = responses;
    revisions.sort_unstable();
    revisions.dedup();
    assert_eq!(revisions.len(), 24);
}

/// Writers of one resource, each at the revision it last saw, answer with what they stored and
/// not with what the next writer stored meanwhile.
#[tokio::test]
async fn successive_writes_of_one_resource_answer_with_their_own_snapshot() {
    let f = Fixture::new("own-snapshot", false).await;
    let path = "/admin/v0/config/resources/client-key/racing";
    let write = |i: usize, condition: (&'static str, String)| {
        f.request(wreq::Method::PUT, path)
            .header(condition.0, condition.1)
            .json(&json!({"spec": {"key": "racing-test-secret"}, "description": format!("writer-{i}")}))
            .send()
    };
    let first = write(0, ("if-none-match", "*".into())).await.unwrap();
    assert_eq!(first.status(), 200);
    let write = &write;
    futures_util::future::join_all((1..9).map(|i| {
        let mut tag = first.headers()["etag"].to_str().unwrap().to_owned();
        let f = &f;
        async move {
            loop {
                let response = write(i, ("if-match", tag)).await.unwrap();
                if response.status() == 412 {
                    let current = f.request(wreq::Method::GET, path).send().await.unwrap();
                    tag = format!("\"{}\"", current.json::<Value>().await.unwrap()["rev"]);
                    continue;
                }
                assert_eq!(response.status(), 200);
                tag = response.headers()["etag"].to_str().unwrap().to_owned();
                let body = response.json::<Value>().await.unwrap();
                assert_eq!(body["resource"]["description"], format!("writer-{i}"));
                assert_eq!(tag, format!("\"{}\"", body["resource"]["rev"]));
                break;
            }
        }
    }))
    .await;
}

#[tokio::test]
async fn concurrent_writes_of_one_resource_at_one_revision_have_one_winner() {
    let f = Fixture::new("one-winner", false).await;
    let path = "/admin/v0/config/resources/client-key/contended";
    let response = f
        .request(wreq::Method::PUT, path)
        .header("if-none-match", "*")
        .json(&json!({"spec": {"key": "contended-test-secret"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let tag = response.headers()["etag"].to_str().unwrap().to_owned();
    let answers = futures_util::future::join_all((0..24).map(|i| {
        let request = f.request(wreq::Method::PUT, path).header("if-match", &tag).json(
            &json!({"spec": {"key": format!("contended-test-secret-{i}")}, "description": format!("writer-{i}")}),
        );
        async move { (i, request.send().await.unwrap().status().as_u16()) }
    }))
    .await;
    let winners: Vec<_> = answers.iter().filter(|(_, status)| *status == 200).collect();
    assert_eq!(winners.len(), 1, "{answers:?}");
    assert_eq!(
        answers.iter().filter(|(_, status)| *status == 412).count(),
        23,
        "{answers:?}"
    );
    let winner = winners[0].0;
    let response = f
        .request(wreq::Method::GET, &format!("{path}?include_secrets=true"))
        .send()
        .await
        .unwrap();
    let stored = response.json::<Value>().await.unwrap();
    assert_eq!(stored["spec"]["key"], format!("contended-test-secret-{winner}"));
    assert_eq!(stored["description"], format!("writer-{winner}"));
}
