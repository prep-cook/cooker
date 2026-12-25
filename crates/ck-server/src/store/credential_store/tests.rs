use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

fn directory() -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "cooker-credential-db-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn rendered_grant_batch_is_durable_before_cache_materialization() {
    let root = directory();
    let store = Arc::new(crate::testing::config_store(&root.join("cooker.db")).unwrap());
    let db = CredentialDb::initialize(store.clone()).unwrap();
    let documents = vec![
        (
            db.auth_dir().join("a.json"),
            br#"{"type":"private","token":"opaque-a"}"#.to_vec(),
        ),
        (
            db.auth_dir().join("b.json"),
            br#"{"type":"private","token":"opaque-b"}"#.to_vec(),
        ),
    ];
    // A real cache failure must not drop the completed batch before retention.
    std::fs::remove_dir_all(db.auth_dir()).unwrap();
    std::fs::write(db.auth_dir(), b"private materialization fault").unwrap();
    assert!(db.granted_command().unwrap().save_documents(&documents).is_err());
    assert_eq!(db.documents().unwrap(), documents);
    let backup = root.join("backup.db");
    std::fs::copy(store.path().unwrap(), &backup).unwrap();
    let cold = Arc::new(crate::testing::config_store(&backup).unwrap());
    let recovered = CredentialDb::initialize(cold.clone()).unwrap();
    for ((path, bytes), (recovered_path, recovered_bytes)) in documents.iter().zip(recovered.documents().unwrap()) {
        assert_eq!(path.file_name(), recovered_path.file_name());
        assert_eq!(bytes, &recovered_bytes);
    }
    std::fs::remove_file(db.auth_dir()).unwrap();
    db.materialize().unwrap();
    for (path, bytes) in &documents {
        assert_eq!(&std::fs::read(path).unwrap(), bytes);
    }
    drop((recovered, cold, db, store));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn consumed_grant_survives_a_checkpoint_error_and_merges_the_next_result() {
    use ck_utils::config_db::installation::{self as installation_effects, Stage};
    let root = directory();
    let store = Arc::new(crate::testing::config_store(&root.join("cooker.db")).unwrap());
    store.import_yaml("server: {port: 8317}\n", "test", "initial").unwrap();
    let db = CredentialDb::initialize(store.clone()).unwrap();
    let a = db.auth_dir().join("a.json");
    let b = db.auth_dir().join("b.json");
    db.save(&a, br#"{"refresh_token":"R0","opaque":[1,2]}"#).unwrap();
    db.save(&b, br#"{"refresh_token":"S0"}"#).unwrap();
    let live = PathBuf::from(crate::testing::database_connection(&store).path().unwrap());
    let failed = installation_effects::once(&live, Stage::BeforeReplace, || {
        Err(std::io::Error::other("checkpoint fault"))
    });
    let r1 = br#"{"refresh_token":"R1","opaque":[1,2]}"#;
    assert!(db.granted_command().unwrap().save(&a, r1).is_err());
    drop(failed);
    let blocked = crate::testing::block_publication(store.path().unwrap());
    assert!(
        store
            .import_yaml("server: {port: 8318}\n", "test", "unrelated")
            .is_err()
    );
    assert!(
        db.granted_command()
            .unwrap()
            .save(&b, br#"{"refresh_token":"S1"}"#)
            .is_err()
    );
    assert_eq!(
        db.read(&a).unwrap().unwrap(),
        br#"{"refresh_token":"R0","opaque":[1,2]}"#
    );
    drop(blocked);
    db.admit_work().unwrap();
    assert_eq!(db.read(&a).unwrap().unwrap(), r1);
    assert_eq!(db.read(&b).unwrap().unwrap(), br#"{"refresh_token":"S1"}"#);
    assert_eq!(
        store.load().unwrap().config.port,
        8317,
        "uninstalled ordinary mutation must not revive"
    );
    drop((db, store));
    assert!(!live.exists(), "settled owner cleans its own workspace");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn unresolved_grant_checkpoint_survives_drop_and_another_database_initialization() {
    let root = directory();
    let path = root.join("cooker.db");
    let store = Arc::new(crate::testing::config_store(&path).unwrap());
    store.import_yaml("server: {port: 8317}\n", "test", "history").unwrap();
    let db = CredentialDb::initialize(store.clone()).unwrap();
    let auth = db.auth_dir().join("a.json");
    db.save(&auth, br#"{"refresh_token":"R0"}"#).unwrap();
    let live = PathBuf::from(crate::testing::database_connection(&store).path().unwrap());
    std::fs::create_dir(root.join("other")).unwrap();
    let blocked = crate::testing::block_publication(&path);
    assert!(
        db.granted_command()
            .unwrap()
            .save(&auth, br#"{"refresh_token":"R1"}"#)
            .is_err()
    );
    drop((db, store));
    assert!(
        live.exists(),
        "normal last-owner drop must retain unresolved recovery data"
    );
    let other = crate::testing::config_store(&root.join("other/another.db")).unwrap();
    assert!(live.exists(), "initialization must not sweep another namespace's grant");
    drop(other);
    drop(blocked);
    let resumed = Arc::new(crate::testing::config_store(&path).unwrap());
    let db = CredentialDb::initialize(resumed.clone()).unwrap();
    assert_eq!(
        db.read(&db.auth_dir().join("a.json")).unwrap().unwrap(),
        br#"{"refresh_token":"R1"}"#
    );
    assert_eq!(resumed.load().unwrap().config.port, 8317);
    assert_eq!(resumed.revisions(10, None).unwrap().len(), 1);
    drop((db, resumed));
    assert!(
        !live.exists(),
        "successful resume returns to ordinary own-workspace cleanup"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn failed_publication_keeps_the_newer_grant_until_an_owner_retry() {
    let root = directory();
    let path = root.join("cooker.db");
    let store = Arc::new(crate::testing::config_store(&path).unwrap());
    store.import_yaml("server: {port: 8317}\n", "test", "").unwrap();
    let db = CredentialDb::initialize(store.clone()).unwrap();
    let auth = db.auth_dir().join("auth.json");
    let old = br#"{"type":"private","access_token":"test-R0"}"#;
    let grant = br#"{"type":"private","access_token":"test-R1"}"#;
    db.save(&auth, old).unwrap();
    let accepted_revision = store.load().unwrap().rev;
    let published = std::fs::read(&path).unwrap();

    let blocked = crate::testing::block_publication(&path);
    assert!(db.save(&auth, grant).is_err());
    assert_eq!(db.read(&auth).unwrap().as_deref(), Some(old.as_slice()));
    {
        let checkpoint = crate::testing::database_connection(&store);
        let retained: Vec<u8> = checkpoint
            .query_row(
                "SELECT bytes FROM credential_document WHERE name = 'local:auth.json'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(retained, grant);
        assert_eq!(
            checkpoint
                .pragma_query_value(None, "integrity_check", |row| row.get::<_, String>(0))
                .unwrap(),
            "ok"
        );
    }
    assert!(
        store
            .import_yaml("server: {port: 8318}\n", "test", "unrelated")
            .is_err()
    );
    assert_eq!(store.load().unwrap().rev, accepted_revision);
    assert_eq!(store.load().unwrap().config.port, 8317);
    assert_eq!(std::fs::read(&path).unwrap(), published);
    drop(blocked);

    // An owner retry first publishes the retained checkpoint, then derives
    // the unrelated change from that state rather than resurrecting R0.
    store.import_yaml("server: {port: 8318}\n", "test", "retry").unwrap();
    assert_eq!(db.read(&auth).unwrap().as_deref(), Some(grant.as_slice()));
    let copy = root.join("standalone.db");
    std::fs::copy(&path, &copy).unwrap();
    let recovered_store = Arc::new(crate::testing::config_store(&copy).unwrap());
    let recovered = CredentialDb::initialize(recovered_store.clone()).unwrap();
    assert_eq!(recovered_store.load().unwrap().config.port, 8318);
    assert_eq!(
        recovered
            .read(&recovered.auth_dir().join("auth.json"))
            .unwrap()
            .as_deref(),
        Some(grant.as_slice())
    );
    drop((recovered, recovered_store, db, store));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn initialize_save_reopen_documents_round_trip() {
    let root = directory();
    let path = root.join("cooker.db");
    let db = CredentialDb::initialize(Arc::new(crate::testing::config_store(&path).unwrap())).unwrap();
    let local = db.auth_dir().join("auth.json");
    let nested = db.auth_dir().join("nested/auth.json");
    let external = root.join("external.json");
    for path in [&local, &nested, &external] {
        db.save(path, b"{\"type\":\"private\"}").unwrap();
        assert_eq!(db.path(&db.name(path).unwrap()).unwrap(), *path);
    }
    assert_eq!(db.name(&local).unwrap(), "local:auth.json");
    assert!(db.name(&nested).unwrap().starts_with("local:nested"));
    assert!(db.name(&external).unwrap().starts_with("external:"));
    let before = db.documents().unwrap();
    drop(db);
    let db = CredentialDb::initialize(Arc::new(crate::testing::config_store(&path).unwrap())).unwrap();
    assert_eq!(db.documents().unwrap(), before);
    drop(db);
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn save_replaces_fifo_symlink_without_reading_target() {
    use std::os::unix::fs::{FileTypeExt as _, symlink};

    let root = directory();
    let db =
        CredentialDb::initialize(Arc::new(crate::testing::config_store(&root.join("cooker.db")).unwrap())).unwrap();
    let path = db.auth_dir().join("auth.json");
    db.save(&path, b"{\"token\":\"before\"}").unwrap();
    std::fs::remove_file(&path).unwrap();
    let fifo = root.join("pipe");
    let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: valid NUL-terminated path in this test's private directory.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    symlink(&fifo, &path).unwrap();

    let bytes = b"{\"token\":\"after\"}";
    let (tx, rx) = std::sync::mpsc::channel();
    let (writer_db, writer_path) = (db.clone(), path.clone());
    let writer = std::thread::spawn(move || tx.send(writer_db.save(&writer_path, bytes)).unwrap());
    rx.recv_timeout(std::time::Duration::from_secs(2))
        .expect("saving must replace the FIFO symlink without opening it")
        .unwrap();
    writer.join().unwrap();

    assert!(std::fs::symlink_metadata(&path).unwrap().file_type().is_file());
    assert!(std::fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo());
    assert_eq!(db.read(&path).unwrap().as_deref(), Some(bytes.as_slice()));
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    drop(db);
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn unix_path_keys_clean_local_nested_and_external_names() {
    let db = CredentialDb {
        store: Arc::new(ConfigStore::memory_with("")),
        dir: "/cache".into(),
    };
    for (path, name, clean) in [
        ("/cache/./auth.json", "local:auth.json", "/cache/auth.json"),
        (
            "/cache/sub/../nested/auth.json",
            "local:nested/auth.json",
            "/cache/nested/auth.json",
        ),
        ("/outside/../external.json", "external:/external.json", "/external.json"),
    ] {
        assert_eq!(db.name(Path::new(path)).unwrap(), name);
        assert_eq!(db.path(name).unwrap(), Path::new(clean));
    }
    assert_eq!(
        credential_path_key(Path::new("./auth.json")).unwrap(),
        std::env::current_dir().unwrap().join("auth.json")
    );
}

#[cfg(windows)]
#[test]
fn windows_disk_and_verbatim_path_keys_round_trip() {
    let db = CredentialDb {
        store: Arc::new(ConfigStore::memory_with("")),
        dir: r"C:\cache".into(),
    };
    for path in [r"C:\cache\nested\..\auth.json", r"\\?\C:\cache\nested\..\auth.json"] {
        assert_eq!(
            credential_path_key(Path::new(path)).unwrap(),
            Path::new(r"C:\cache\auth.json")
        );
        assert_eq!(db.name(Path::new(path)).unwrap(), "local:auth.json");
        assert_eq!(db.path("local:auth.json").unwrap(), Path::new(r"C:\cache\auth.json"));
    }
    let path = Path::new(r"\\?\D:\external\auth.json");
    assert_eq!(db.name(path).unwrap(), r"external:D:\external\auth.json");
    assert_eq!(
        db.path(&db.name(path).unwrap()).unwrap(),
        Path::new(r"D:\external\auth.json")
    );
}

#[test]
fn raw_documents_and_deletions_survive_a_discarded_cache() {
    let root = directory();
    let original = b"{\n  \"type\":\"opaque-type\",\"opaque\":{\"secret\":\"first\"}\n}\n";
    let path = root.join("cooker.db");
    let store = Arc::new(crate::testing::config_store(&path).unwrap());
    store
        .import_yaml("server: {port: 8317}\n", "test", "preinitialized config")
        .unwrap();
    let config_head = store.snapshot().unwrap().0;
    let db = CredentialDb::initialize(store.clone()).unwrap();
    let auth = db.auth_dir().join("auth.json");
    db.save(&auth, original).unwrap();
    assert_eq!(db.read(&auth).unwrap().unwrap(), original);
    let updated = b"{\"type\":\"opaque-type\",\"opaque\":[1,2],\"access_token\":\"second\"}\n";
    db.save(&auth, updated).unwrap();
    assert_eq!(store.snapshot().unwrap().0, config_head);
    assert!(!store.load().unwrap().text.contains("second"));
    let dir = db.auth_dir();
    drop(db);
    drop(store);
    std::fs::remove_dir_all(&dir).unwrap();
    let db = CredentialDb::initialize(Arc::new(crate::testing::config_store(&path).unwrap())).unwrap();
    assert_eq!(std::fs::read(&auth).unwrap(), updated);
    std::fs::remove_file(&auth).unwrap();
    db.delete(&auth).unwrap();
    drop(db);
    std::fs::remove_dir_all(&dir).unwrap();
    let db = CredentialDb::initialize(Arc::new(crate::testing::config_store(&path).unwrap())).unwrap();
    assert!(db.read(&auth).unwrap().is_none());
    assert!(!auth.exists());
    drop(db);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn canonical_scan_preserves_external_documents_and_auth_indexes_across_restart() {
    let root = directory();
    let path = root.join("cooker.db");
    let store = Arc::new(crate::testing::config_store(&path).unwrap());
    store.import_yaml("oauth: {}\n", "test", "").unwrap();
    let db = CredentialDb::initialize(store.clone()).unwrap();
    let nested = db.auth_dir().join("nested/auth.json");
    let external = root.join("explicit.json");
    let bytes = br#"{"type":"claude","access_token":"durable","opaque":{"extension":"kept"}}"#;
    db.save(&nested, bytes).unwrap();
    db.save(&external, bytes).unwrap();
    let mut cfg = store.load().unwrap().config;
    cfg.auth_dir = db.auth_dir();
    let identities = |db: &CredentialDb| {
        db.scan(&cfg)
            .unwrap()
            .credentials
            .iter()
            .map(|c| (c.id.clone(), ck_provider::credentials::auth_index(c)))
            .collect::<Vec<_>>()
    };
    let before = identities(&db);
    assert_eq!(before.len(), 2);
    let dir = db.auth_dir();
    drop(db);
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_file(&external).unwrap();
    let db = CredentialDb::initialize(Arc::new(crate::testing::config_store(&path).unwrap())).unwrap();
    assert_eq!(identities(&db), before);
    assert_eq!(db.read(&nested).unwrap().unwrap(), bytes);
    assert_eq!(std::fs::read(&external).unwrap(), bytes);
    drop(db);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn failed_batch_is_atomic_and_restores_working_documents() {
    let root = directory();
    let store = Arc::new(crate::testing::config_store(&root.join("cooker.db")).unwrap());
    let db = CredentialDb::initialize(store.clone()).unwrap();
    let first = db.auth_dir().join("first.json");
    let second = db.auth_dir().join("second.json");
    db.save(&first, b"{\"old\":true}").unwrap();
    let blocked = crate::testing::block_checkpoint_install(&store);
    assert!(
        db.write_files(&[first.clone(), second.clone()], || {
            std::fs::write(&first, b"{\"new\":true}")?;
            std::fs::write(&second, b"{\"new\":true}")?;
            Ok(())
        })
        .is_err()
    );
    assert_eq!(db.read(&first).unwrap().unwrap(), b"{\"old\":true}");
    assert_eq!(std::fs::read(&first).unwrap(), b"{\"old\":true}");
    assert!(db.read(&second).unwrap().is_none());
    assert!(!second.exists());
    drop(blocked);
    drop(db);
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn cooldown_records_survive_removal_of_working_directory() {
    let root = directory();
    let path = root.join("cooker.db");
    let db = CredentialDb::initialize(Arc::new(crate::testing::config_store(&path).unwrap())).unwrap();
    let records = vec![Record {
        auth_id: "auth.json".into(),
        model: "model".into(),
        reason: "quota".into(),
        ..Record::default()
    }];
    Backend::save(&*db, records, SystemTime::now()).unwrap();
    let dir = db.auth_dir();
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
    let db = CredentialDb::initialize(Arc::new(crate::testing::config_store(&path).unwrap())).unwrap();
    let saved = Backend::load(&*db).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(
        (&saved[0].auth_id, &saved[0].model, &saved[0].reason),
        (&"auth.json".to_owned(), &"model".to_owned(), &"quota".to_owned())
    );
    drop(db);
    std::fs::remove_dir_all(root).unwrap();
}
