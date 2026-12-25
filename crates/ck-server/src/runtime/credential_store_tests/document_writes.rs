//! Commits, patches and saves of credential documents.

use super::*;

#[test]
fn failed_sqlite_saves_never_publish_patches_equal_file_commits_or_normalization() {
    let dir = std::env::temp_dir().join(format!("cooker-runtime-sqlite-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let before = br#"{"type":"codex","access_token":"before","refresh_token":"rt"}"#;
    std::fs::write(dir.join("codex.json"), before).unwrap();
    let (database, backend) = sqlite_backend(&dir);
    let mut cfg = Config::parse("").unwrap();
    cfg.auth_dir = backend.auth_dir();
    let scan = backend.scan(&cfg).unwrap();
    let store = store_over(scan.credentials, backend.clone());
    store.note_loaded(&scan.read);
    let original = store.get("codex.json").unwrap();
    let path = cfg.auth_dir.join("codex.json");
    let epoch = store.epoch();
    let blocked = crate::testing::block_checkpoint_install(&database);

    let mut patch = MetadataPatch::default();
    patch.set.insert("access_token".into(), "after".into());
    assert!(matches!(
        store.apply_patch(&original.id, original.revision, &patch),
        Err(PatchError::Io(_))
    ));
    assert!(Arc::ptr_eq(&original, &store.get(&original.id).unwrap()));

    let mut next = Credential::clone(&original);
    patch.apply(&mut next.metadata);
    let bytes = serde_json::to_vec(&next.metadata).unwrap();
    // Equal working bytes still need a durable acknowledgement before publication.
    std::fs::write(&path, &bytes).unwrap();
    let commit = Commit {
        disk: Some(Some(sha256(before))),
        bytes,
        write: false,
        doc: None,
    };
    assert!(matches!(
        store.commit_file_backed(&original.id, original.revision, commit, Some(next)),
        Err(PatchError::Io(_))
    ));
    assert!(matches!(store.persist_credential(&original), Err(PatchError::Io(_))));
    assert!(Arc::ptr_eq(&original, &store.get(&original.id).unwrap()));
    assert_eq!(store.epoch(), epoch);
    assert!(!store.persisted.lock().unwrap().contains_key(&original.id));
    assert_eq!(backend.read(&path).unwrap().as_deref(), Some(before.as_slice()));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    drop(blocked);
    drop(store);
    drop(backend);
    drop(database);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn sqlite_file_commit_checks_sql_cas_after_working_file_removal() {
    let dir = std::env::temp_dir().join(format!("cooker-runtime-cas-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let before = br#"{"type":"codex","access_token":"before"}"#;
    std::fs::write(dir.join("codex.json"), before).unwrap();
    let (database, backend) = sqlite_backend(&dir);
    let mut cfg = Config::parse("").unwrap();
    cfg.auth_dir = backend.auth_dir();
    let store = store_over(ck_provider::credentials::from_auth_dir(&cfg), backend.clone());
    let original = store.get("codex.json").unwrap();
    let path = cfg.auth_dir.join("codex.json");
    std::fs::remove_file(&path).unwrap();
    let mut next = Credential::clone(&original);
    next.metadata.insert("note".into(), "saved".into());
    let bytes = serde_json::to_vec(&next.metadata).unwrap();
    let commit = Commit {
        disk: Some(Some(sha256(before))),
        bytes: bytes.clone(),
        write: true,
        doc: None,
    };
    store
        .commit_file_backed(&original.id, original.revision, commit, Some(next))
        .unwrap();
    assert_eq!(backend.read(&path).unwrap().as_deref(), Some(bytes.as_slice()));
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    let published = store.get("codex.json").unwrap();
    assert!(published.revision > original.revision);
    assert_eq!(published.metadata["note"], "saved");
    let external = br#"{"type":"codex","access_token":"external"}"#;
    backend.save(&path, external).unwrap();
    let commit = Commit {
        disk: Some(Some(sha256(&bytes))),
        bytes,
        write: true,
        doc: None,
    };
    assert!(matches!(
        store.commit_file_backed(
            &published.id,
            published.revision,
            commit,
            Some(Credential::clone(&published))
        ),
        Err(PatchError::Stale { .. })
    ));
    assert!(Arc::ptr_eq(&published, &store.get("codex.json").unwrap()));
    assert_eq!(backend.read(&path).unwrap().as_deref(), Some(external.as_slice()));
    drop(store);
    drop(backend);
    drop(database);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn sqlite_equal_file_commit_preserves_raw_sql_bytes_after_working_file_removal() {
    let dir = std::env::temp_dir().join(format!("cooker-runtime-raw-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let before = b"{\n  \"type\": \"codex\",\n  \"access_token\": \"before\"\n}\n";
    let document: Value = serde_json::from_slice(before).unwrap();
    let compact = serde_json::to_vec(&document).unwrap();
    assert_ne!(compact, before);
    assert_eq!(serde_json::from_slice::<Value>(&compact).unwrap(), document);
    std::fs::write(dir.join("codex.json"), before).unwrap();
    let (database, backend) = sqlite_backend(&dir);
    let mut cfg = Config::parse("").unwrap();
    cfg.auth_dir = backend.auth_dir();
    let store = store_over(ck_provider::credentials::from_auth_dir(&cfg), backend.clone());
    let original = store.get("codex.json").unwrap();
    let epoch = store.epoch();
    let path = cfg.auth_dir.join("codex.json");
    std::fs::remove_file(&path).unwrap();
    let commit = Commit {
        disk: Some(Some(sha256(before))),
        bytes: compact,
        write: false,
        doc: None,
    };
    store
        .commit_file_backed(
            &original.id,
            original.revision,
            commit,
            Some(Credential::clone(&original)),
        )
        .unwrap();

    assert_eq!(backend.read(&path).unwrap().as_deref(), Some(before.as_slice()));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let published = store.get("codex.json").unwrap();
    assert!(published.revision > original.revision);
    assert_eq!(published.metadata, original.metadata);
    assert_eq!(store.epoch(), epoch + 1);
    let provenance = store.provenance(&published.id).unwrap();
    assert_eq!(provenance.revision, published.revision);
    assert_eq!(provenance.sha256, sha256(before));
    drop(store);
    drop(backend);
    drop(database);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn patch_persists_atomically_preserves_unknown_fields_and_rejects_stale() {
    let dir = std::env::temp_dir().join(format!("cooker-store-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("claude-a.json");
    std::fs::write(
        &path,
        r#"{"type":"claude","access_token":"old","zz_unknown":{"k":[1,2]}}"#,
    )
    .unwrap();
    // A stale temp-file-looking path and a symlink must not be reused or followed.
    let victim = dir.join("victim");
    std::fs::write(&victim, "keep").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        &victim,
        dir.join(format!(".claude-a.json.{}.0.tmp", std::process::id())),
    )
    .unwrap();
    let mut cfg = Config::parse("").unwrap();
    cfg.auth_dir = dir.clone();
    let store = test_store(ck_provider::credentials::from_auth_dir(&cfg));
    let rev = store.get("claude-a.json").unwrap().revision;

    let mut patch = MetadataPatch::default();
    patch.set.insert("access_token".into(), "new".into());
    patch.set.insert("email".into(), "a@x.test".into());
    patch.set.insert("disabled".into(), true.into());
    let updated = store.apply_patch("claude-a.json", rev, &patch).unwrap();
    assert!(updated.revision > rev);
    assert!(updated.disabled);
    assert_eq!(updated.label, "a@x.test", "derived label follows the new email");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "{\"type\":\"claude\",\"access_token\":\"new\",\"zz_unknown\":{\"k\":[1,2]},\"email\":\"a@x.test\",\"disabled\":true}\n"
    );
    #[cfg(unix)]
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(
        std::fs::read_to_string(&victim).unwrap(),
        "keep",
        "symlink target untouched"
    );
    assert!(
        select(&store, "claude").is_none(),
        "patched-disabled credential leaves rotation"
    );

    assert_eq!(
        store.apply_patch("claude-a.json", rev, &patch).unwrap_err(),
        PatchError::Stale {
            current: updated.revision
        }
    );
    assert_eq!(
        store.apply_patch("nope.json", 0, &patch).unwrap_err(),
        PatchError::NotFound
    );
    let mut retype = MetadataPatch::default();
    retype.set.insert("type".into(), "codex".into());
    assert_eq!(
        store
            .apply_patch("claude-a.json", updated.revision, &retype)
            .unwrap_err(),
        PatchError::TypeIsImmutable
    );
    let leftovers: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.ends_with(".tmp") && !n.ends_with(".0.tmp"))
        .collect();
    assert!(leftovers.is_empty(), "no temp files left behind: {leftovers:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A whole-document save of one credential running alongside token refreshes of
/// another never reinstalls a stale copy of it: every refresh finds the revision it
/// left.
#[test]
fn a_document_save_never_undoes_a_concurrent_patch() {
    let dir = std::env::temp_dir().join(format!("cooker-save-patch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("refreshed.json"), r#"{"type":"claude","refresh_token":"r0"}"#).unwrap();
    std::fs::write(dir.join("saved.json"), r#"{"type":"claude"}"#).unwrap();
    let mut cfg = Config::parse("").unwrap();
    cfg.auth_dir = dir.clone();
    let store = test_store(ck_provider::credentials::from_auth_dir(&cfg));
    let saver = {
        let store = store.clone();
        std::thread::spawn(move || {
            for n in 0..500 {
                let current = store.get("saved.json").unwrap();
                let mut next = Credential::clone(&current);
                next.metadata.insert("n".into(), n.into());
                let bytes = serde_json::to_vec(&next.metadata).unwrap();
                store
                    .replace_file_backed("saved.json", current.revision, &bytes, Some(next))
                    .unwrap_or_else(|e| panic!("save {n} was refused: {e:?}"));
            }
        })
    };
    let mut revision = store.get("refreshed.json").unwrap().revision;
    for n in 1..=500 {
        let mut patch = MetadataPatch::default();
        patch.set.insert("refresh_token".into(), format!("r{n}").into());
        revision = store
            .apply_patch("refreshed.json", revision, &patch)
            .unwrap_or_else(|e| panic!("refresh {n} was undone: {e:?}"))
            .revision;
    }
    saver.join().unwrap();
    let refreshed = store.get("refreshed.json").unwrap();
    assert_eq!(refreshed.revision, revision);
    assert_eq!(refreshed.metadata["refresh_token"], "r500");
    assert_eq!(store.get("saved.json").unwrap().metadata["n"], 499);
    assert_eq!(store.snapshot().len(), 2);
    std::fs::remove_dir_all(&dir).unwrap();
}
