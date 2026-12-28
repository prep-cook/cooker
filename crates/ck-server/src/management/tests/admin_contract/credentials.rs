//! Credential uploads, batches and sources.

use super::*;

#[tokio::test]
async fn multipart_credential_upload_keeps_partial_success() {
    let f = Fixture::new("legacy-partial-upload", false).await;
    let data = r#"{"type":"claude","disabled":false,"access_token":"legacy-fixture"}"#;
    let body = format!(
        "--batch\r\nContent-Disposition: form-data; name=\"files\"; filename=\"legacy-good.json\"\r\nContent-Type: application/json\r\n\r\n{data}\r\n--batch\r\nContent-Disposition: form-data; name=\"files\"; filename=\"legacy-bad.json\"\r\nContent-Type: application/json\r\n\r\n{{\r\n--batch--\r\n"
    );
    let response = f
        .request(wreq::Method::POST, "/admin/v0/credentials")
        .header("if-none-match", "*")
        .header("content-type", "multipart/form-data; boundary=batch")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 207);
    let reply: Value = response.json().await.unwrap();
    assert_eq!(reply["saved"], json!(["legacy-good.json"]));
    assert_eq!(reply["failed"][0]["name"], "legacy-bad.json");
    assert_eq!(reply["failed"][0]["code"], "invalid_credential");
    assert_eq!(download_credential(&f, "legacy-good.json").await, data.as_bytes());
}

#[tokio::test]
async fn credential_batch_preserves_bytes_and_is_in_the_portable_snapshot() {
    let f = Fixture::new("credential-batch", false).await;
    let first = b" \n{ \"type\":\"claude\", \"access_token\":\"fixture-only\", \"opaque\": [1,true,null] }\n";
    let second = b"{\"type\":\"custom-extension\",\"private_extension\":{\"z\":2,\"a\":1}}\n";
    let head = f.head();
    let response = f
        .request(wreq::Method::POST, "/admin/v0/credential-sources/batch")
        .json(&json!({"documents": [new_document("a.json", first), new_document("b.json", second)]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(download_credential(&f, "a.json").await, first);
    assert_eq!(download_credential(&f, "b.json").await, second);
    assert_eq!(f.head(), head, "credentials do not create configuration revisions");

    let copy = f.dir.join("portable.db");
    std::fs::copy(f.state.config_store().path().unwrap(), &copy).unwrap();
    let store = Arc::new(crate::testing::config_store(&copy).unwrap());
    let db = crate::store::credential_store::CredentialDb::initialize(store.clone()).unwrap();
    assert_eq!(db.read(&db.auth_dir().join("a.json")).unwrap().unwrap(), first);
    assert_eq!(db.read(&db.auth_dir().join("b.json")).unwrap().unwrap(), second);
    drop((db, store));

    use sha2::Digest as _;
    let mut update = batch_document("a.json", second);
    update["if_match"] = format!("{:x}", sha2::Sha256::digest(first)).into();
    let mut create = batch_document("c.json", first);
    create["if_none_match"] = true.into();
    let response = f
        .request(wreq::Method::POST, "/admin/v0/credential-sources/batch")
        .json(&json!({"documents": [update, create]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(download_credential(&f, "a.json").await, second);
    assert_eq!(download_credential(&f, "c.json").await, first);
    assert_eq!(f.head(), head);
}

#[tokio::test]
async fn credential_sources_hold_no_document_bytes_unless_asked() {
    use base64::Engine as _;
    let f = Fixture::new("credential-mask", false).await;
    let data = br#"{"type":"claude","access_token":"sk-fake-masked-token"}"#;
    let response = f
        .request(wreq::Method::POST, "/admin/v0/credential-sources/batch")
        .json(&json!({"documents": [new_document("masked.json", data)]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    for query in ["", "?include_secrets=false"] {
        let path = format!("/admin/v0/credential-sources{query}");
        let response = f.request(wreq::Method::GET, &path).send().await.unwrap();
        assert_eq!(response.status(), 200);
        let body = response.text().await.unwrap();
        let listed: Value = serde_json::from_str(&body).unwrap();
        let documents = listed["credential_sources"].as_array().unwrap();
        assert!(documents.iter().any(|it| it["name"] == "masked.json"), "{body}");
        assert!(documents.iter().all(|it| it.get("data").is_none()), "{body}");
        let encoded = base64::engine::general_purpose::STANDARD.encode(data);
        assert!(
            !body.contains("sk-fake-masked-token") && !body.contains(&encoded),
            "{body}"
        );
    }
}

/// Marks the re-executed test process that runs under a lowered descriptor limit.
#[cfg(unix)]
const LOW_NOFILE_CHILD: &str = "CK_ADMIN_CONTRACT_LOW_NOFILE_CHILD";

/// One batch must not hold a descriptor per document: the child lowers only its own soft
/// `RLIMIT_NOFILE` before any runtime exists, so the parent and other tests keep theirs.
#[cfg(unix)]
#[test]
fn credential_batch_of_2000_documents_fits_a_1024_descriptor_limit() {
    const NAME: &str = concat!(
        module_path!(),
        "::credential_batch_of_2000_documents_fits_a_1024_descriptor_limit"
    );
    if std::env::var_os(LOW_NOFILE_CHILD).is_some() {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: getrlimit and setrlimit only read and write the given struct.
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) }, 0);
        assert!(limit.rlim_max >= 1024, "hard descriptor limit below 1024");
        limit.rlim_cur = 1024;
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(large_credential_batch(2000));
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            NAME.split_once("::").unwrap().1,
            "--nocapture",
            "--test-threads=1",
        ])
        .env(LOW_NOFILE_CHILD, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "low-descriptor child failed ({}):\n--- stdout\n{stdout}\n--- stderr\n{stderr}",
        output.status
    );
}

#[cfg(unix)]
async fn large_credential_batch(count: usize) {
    use base64::Engine as _;
    let f = Fixture::new("credential-batch-low-nofile", false).await;
    let expected: std::collections::BTreeMap<String, Vec<u8>> = (0..count)
        .map(|i| {
            let name = format!("low-nofile-{i:04}.json");
            let data = format!(r#"{{"type":"claude","access_token":"low-nofile-fixture-{i:04}"}}"#);
            (name, data.into_bytes())
        })
        .collect();
    let documents: Vec<_> = expected.iter().map(|(name, data)| new_document(name, data)).collect();
    let response = f
        .request(wreq::Method::POST, "/admin/v0/credential-sources/batch")
        .json(&json!({ "documents": documents }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body: Value = response.json().await.unwrap();
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["saved"], count);

    let response = f
        .request(wreq::Method::GET, "/admin/v0/credential-sources?include_secrets=true")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    let canonical: std::collections::BTreeMap<String, Vec<u8>> = body["credential_sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|document| {
            let data = document["data"].as_str().unwrap();
            (
                document["name"].as_str().unwrap().to_owned(),
                base64::engine::general_purpose::STANDARD.decode(data).unwrap(),
            )
        })
        .collect();
    assert!(canonical == expected, "canonical documents differ from the batch");

    let copy = f.dir.join("portable.db");
    std::fs::copy(f.state.config_store().path().unwrap(), &copy).unwrap();
    let store = Arc::new(crate::testing::config_store(&copy).unwrap());
    let db = crate::store::credential_store::CredentialDb::initialize(store.clone()).unwrap();
    let portable: std::collections::BTreeMap<String, Vec<u8>> = db
        .documents()
        .unwrap()
        .into_iter()
        .map(|(path, bytes)| (path.file_name().unwrap().to_str().unwrap().to_owned(), bytes))
        .collect();
    assert!(portable == expected, "portable snapshot differs from the batch");
}

/// A batch touching a document whose lock a refresh holds waits for it without holding
/// the store, then checks its source conditions again against what the refresh wrote.
#[tokio::test]
async fn credential_batch_waits_for_a_held_document_lock_and_rechecks_its_source() {
    use sha2::Digest as _;
    let f = Fixture::new("credential-batch-busy", false).await;
    let seed = br#"{"type":"claude","access_token":"busy-seed-fixture"}"#;
    let refreshed = br#"{"type":"claude","access_token":"busy-refreshed-fixture"}"#;
    let replacement = br#"{"type":"claude","access_token":"busy-replacement-fixture"}"#;
    let response = f
        .request(wreq::Method::POST, "/admin/v0/credential-sources/batch")
        .json(&json!({"documents": [new_document("busy.json", seed)]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let db = f.rt.store().credential_backend();
    let busy = db.auth_dir().join("busy.json");
    let post = |documents: Value| {
        f.request(wreq::Method::POST, "/admin/v0/credential-sources/batch")
            .json(&json!({ "documents": documents }))
            .send()
    };
    let mut stale = batch_document("busy.json", replacement);
    stale["if_match"] = format!("{:x}", sha2::Sha256::digest(seed)).into();
    let mut current = batch_document("busy.json", replacement);
    current["if_match"] = format!("{:x}", sha2::Sha256::digest(refreshed)).into();

    for (document, status, kept) in [(stale, 412, &refreshed[..]), (current, 200, &replacement[..])] {
        let refresh = ck_provider::codex_siwc_bind::lock_file(&busy).unwrap();
        let waiting = post(json!([document, new_document("waiting-peer.json", seed)]));
        tokio::pin!(waiting);
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut waiting)
                .await
                .is_err(),
            "the batch waits for the refresh"
        );
        // The waiting batch holds neither the management nor the store gate.
        let unrelated = new_document(&format!("unrelated-{status}.json"), seed);
        let other = post(json!([unrelated])).await.unwrap();
        assert_eq!(other.status(), 200);
        db.save(&busy, refreshed).unwrap();
        drop(refresh);
        let response = waiting.await.unwrap();
        assert_eq!(response.status(), status);
        assert_eq!(db.read(&busy).unwrap().unwrap(), kept);
        let peer = db.auth_dir().join("waiting-peer.json");
        assert_eq!(db.read(&peer).unwrap().is_some(), status == 200, "all or nothing");
    }
}

/// Sends `update` beside each refused deletion: neither source nor the database changes.
async fn refused_deletions_change_nothing(f: &Fixture, update: &Value, hash: &str, seed: &[u8]) {
    let before = std::fs::read(f.state.config_store().path().unwrap()).unwrap();
    for (bad, status) in [
        (json!({"name":"b.json","if_match":"00".repeat(32)}), 412),
        (json!({"name":"../outside.json","if_match":hash}), 400),
        (json!({"name":"a.json","if_match":hash}), 400),
        (json!({"name":"b.json"}), 428),
    ] {
        let response = f
            .request(wreq::Method::POST, "/admin/v0/credential-sources/batch")
            .json(&json!({"documents":[update],"deletions":[bad]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        assert_eq!(download_credential(f, "a.json").await, seed);
        assert_eq!(download_credential(f, "b.json").await, seed);
        assert_eq!(std::fs::read(f.state.config_store().path().unwrap()).unwrap(), before);
    }
}

/// Deletes the only source left, once: the same captured deletion is refused after.
async fn delete_last_source_once(f: &Fixture, held: &[u8]) {
    use sha2::Digest as _;
    let remove_last = json!({"deletions":[{"name":"a.json","if_match":format!("{:x}",sha2::Sha256::digest(held))}]});
    let response = f
        .request(wreq::Method::POST, "/admin/v0/credential-sources/batch")
        .json(&remove_last)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let receipt: Value = response.json().await.unwrap();
    assert_eq!(receipt["saved"], 0);
    assert_eq!(receipt["deleted"], 1);
    assert_eq!(
        f.request(wreq::Method::POST, "/admin/v0/credential-sources/batch")
            .json(&remove_last)
            .send()
            .await
            .unwrap()
            .status(),
        412,
        "a captured deletion cannot succeed after the source is gone"
    );
}

#[tokio::test]
async fn credential_batch_saves_and_deletes_atomically_with_raw_source_conditions() {
    use sha2::Digest as _;
    let f = Fixture::new("credential-batch-delete", false).await;
    let seed = br#"{"type":"claude","access_token":"original-fixture","opaque":{"keep":true}}"#;
    let replacement = br#" {"type":"claude","access_token":"replacement-fixture","opaque":[2,true]}
"#;
    let response = f
        .request(wreq::Method::POST, "/admin/v0/credential-sources/batch")
        .json(&json!({"documents":[new_document("a.json",seed),new_document("b.json",seed)]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let head = f.head();
    let removed_path = f.rt.config().auth_dir.join("b.json");
    assert!(f.rt.store().snapshot().iter().any(
        |credential| matches!(&credential.source, ck_provider::credential::Source::File(path) if path == &removed_path)
    ));
    let hash = format!("{:x}", sha2::Sha256::digest(seed));
    let mut update = batch_document("a.json", replacement);
    update["if_match"] = hash.clone().into();
    let deletion = json!({"name":"b.json","if_match":hash});
    refused_deletions_change_nothing(&f, &update, &hash, seed).await;
    let blocked = crate::testing::block_checkpoint_install(f.state.config_store());
    let response = f
        .request(wreq::Method::POST, "/admin/v0/credential-sources/batch")
        .json(&json!({"documents":[update],"deletions":[deletion]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 500);
    assert_eq!(download_credential(&f, "a.json").await, seed);
    assert_eq!(download_credential(&f, "b.json").await, seed);
    assert_eq!(std::fs::read(f.rt.config().auth_dir.join("b.json")).unwrap(), seed);
    drop(blocked);
    let response = f
        .request(wreq::Method::POST, "/admin/v0/credential-sources/batch")
        .json(&json!({"documents":[update],"deletions":[deletion]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let receipt: Value = response.json().await.unwrap();
    assert_eq!(receipt["saved"], 1);
    assert_eq!(receipt["deleted"], 1);
    assert_eq!(download_credential(&f, "a.json").await, replacement);
    assert_eq!(
        f.request(wreq::Method::GET, "/admin/v0/credentials/b.json/download")
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert!(!f.rt.config().auth_dir.join("b.json").exists());
    assert!(
        !f.rt.store().snapshot().iter().any(
            |credential| matches!(&credential.source, ck_provider::credential::Source::File(path) if path == &removed_path)
        ),
        "removed credential must be revoked before acknowledgement"
    );
    assert_eq!(
        f.head(),
        head,
        "credential deletion must not restore/change configuration history"
    );
    let copy = f.dir.join("mixed-portable.db");
    std::fs::copy(f.state.config_store().path().unwrap(), &copy).unwrap();
    let store = Arc::new(crate::testing::config_store(&copy).unwrap());
    let db = crate::store::credential_store::CredentialDb::initialize(store.clone()).unwrap();
    assert_eq!(db.read(&db.auth_dir().join("a.json")).unwrap().unwrap(), replacement);
    assert!(db.read(&db.auth_dir().join("b.json")).unwrap().is_none());
    delete_last_source_once(&f, replacement).await;
}
#[tokio::test]
async fn credential_batch_rejects_a_later_invalid_or_conflicting_document_without_partial_writes() {
    let f = Fixture::new("credential-batch-rejected", false).await;
    let seed = br#"{"type":"claude","disabled":false,"access_token":"original-fixture"}"#;
    for name in ["a.json", "b.json"] {
        let response = f
            .request(wreq::Method::POST, &format!("/admin/v0/credentials?name={name}"))
            .header("if-none-match", "*")
            .body(seed.to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
    }
    let before = std::fs::read(f.state.config_store().path().unwrap()).unwrap();
    let revision = f.state.config_store().load().unwrap().rev;
    let mut config_watch = f.rt.subscribe_config();
    let runtime_tokens = || {
        let mut tokens: Vec<_> =
            f.rt.store()
                .snapshot()
                .iter()
                .map(|credential| (credential.id.clone(), credential.str("access_token").map(str::to_owned)))
                .collect();
        tokens.sort();
        tokens
    };
    let runtime_before = runtime_tokens();
    assert_eq!(runtime_before.len(), 2);
    assert!(
        runtime_before
            .iter()
            .all(|(_, token)| token.as_deref() == Some("original-fixture"))
    );
    let replacement = br#"{"type":"claude","access_token":"replacement-fixture"}"#;
    let mut conflict = batch_document("b.json", replacement);
    conflict["if_match"] = "00".repeat(32).into();
    let mut exists = batch_document("b.json", replacement);
    exists["if_none_match"] = true.into();
    let invalid = replacing("b.json", b"{", seed);
    for (later, status) in [(invalid, 400), (conflict, 412), (exists, 412)] {
        let response = f
            .request(wreq::Method::POST, "/admin/v0/credential-sources/batch")
            .json(&json!({"documents": [replacing("a.json", replacement, seed), later]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        assert_eq!(download_credential(&f, "a.json").await, seed);
        assert_eq!(download_credential(&f, "b.json").await, seed);
        assert_eq!(std::fs::read(f.state.config_store().path().unwrap()).unwrap(), before);
        // Rejection publishes no runtime credential and no configuration revision.
        assert_eq!(runtime_tokens(), runtime_before);
        assert_eq!(f.state.config_store().load().unwrap().rev, revision);
        assert!(config_watch.try_next().is_none());
    }
    // The same observation sees an admitted batch, so the checks above are not vacuous.
    let response = f
        .request(wreq::Method::POST, "/admin/v0/credential-sources/batch")
        .json(&json!({"documents": [replacing("a.json", replacement, seed)]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_ne!(std::fs::read(f.state.config_store().path().unwrap()).unwrap(), before);
    assert!(
        runtime_tokens()
            .iter()
            .any(|(_, token)| token.as_deref() == Some("replacement-fixture"))
    );
}

#[tokio::test]
async fn credential_batch_requires_authentication_and_refuses_host_paths() {
    let f = Fixture::new("credential-batch-paths", false).await;
    let bytes = br#"{"type":"claude","access_token":"fixture-only"}"#;
    let response = f
        .client
        .post(format!("{}/admin/v0/credential-sources/batch", f.base))
        .body("not valid JSON")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401, "authenticate before parsing the batch");
    let outside = f.dir.join("outside.json");
    std::fs::write(&outside, b"untouched").unwrap();
    let before = std::fs::read(f.state.config_store().path().unwrap()).unwrap();
    let response = f
        .request(wreq::Method::POST, "/admin/v0/credential-sources/batch?dry_run=true")
        .json(&json!({"documents": [new_document("good.json", bytes)]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400, "unsupported dry run must not write credentials");
    assert_eq!(std::fs::read(f.state.config_store().path().unwrap()).unwrap(), before);
    for name in [
        outside.to_str().unwrap(),
        "../outside.json",
        "nested/a.json",
        "C:\\outside.json",
    ] {
        let response = f
            .request(wreq::Method::POST, "/admin/v0/credential-sources/batch")
            .json(&json!({"documents": [new_document("good.json", bytes), new_document(name, bytes)]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400);
        assert_eq!(std::fs::read(&outside).unwrap(), b"untouched");
        assert_eq!(std::fs::read(f.state.config_store().path().unwrap()).unwrap(), before);
    }
}

#[tokio::test]
async fn credential_sources_are_coherent_managed_bytes_not_cache_or_sql_reads() {
    use base64::Engine as _;
    use sha2::Digest as _;
    let f = Fixture::new("credential-sources-memory", false).await;
    let db = f.rt.store().credential_backend();
    let bytes = b" \n{\"opaque\":{\"future\":[1,true]}}\n";
    let path = db.auth_dir().join("opaque.json");
    db.save(&path, bytes).unwrap();
    db.save(&f.dir.join("external.json"), br#"{"external":"not a managed target"}"#)
        .unwrap();
    std::fs::write(&path, b"untrusted cache edit").unwrap();
    let storage = crate::testing::database_connection(f.state.config_store());
    storage.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let response = f
        .request(wreq::Method::GET, "/admin/v0/credential-sources?include_secrets=true")
        .send()
        .await;
    storage.execute_batch("ROLLBACK").unwrap();
    drop(storage);
    let response = response.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["auth_dir"], db.auth_dir().to_str().unwrap());
    let documents = body["credential_sources"].as_array().unwrap();
    assert_eq!(documents.len(), 1, "never authorize arbitrary external host paths");
    assert_eq!(documents[0]["name"], "opaque.json");
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(documents[0]["data"].as_str().unwrap())
            .unwrap(),
        bytes
    );
    assert_eq!(documents[0]["sha256"], format!("{:x}", sha2::Sha256::digest(bytes)));
}
