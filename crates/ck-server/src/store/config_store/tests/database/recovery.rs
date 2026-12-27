//! Recovery of the live database and its temporary namespaces.

use super::*;

#[test]
fn empty_and_corrupt_live_files_fall_back_to_the_snapshot() {
    let (dir, path) = database_path("bad-live");
    let store = crate::testing::config_store(&path).unwrap();
    store
        .commit(&[put("setting", "server", json!({"port":8350}))], "t", "", false)
        .unwrap();
    let live = live_path(&store);
    drop(store);
    for bytes in [b"".as_slice(), b"not a SQLite database".as_slice()] {
        std::fs::create_dir_all(live.parent().unwrap().join("refs")).unwrap();
        std::fs::write(&live, bytes).unwrap();
        let reopened = crate::testing::config_store(&path).unwrap();
        assert_eq!(
            reopened.get(Kind::Setting, "server").unwrap().unwrap().spec["port"],
            8350
        );
        drop(reopened);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn schema_empty_nonzero_live_file_falls_back_to_the_snapshot() {
    let (dir, path) = database_path("schema-empty-live");
    let store = crate::testing::config_store(&path).unwrap();
    store
        .commit(&[put("setting", "server", json!({"port":8370}))], "t", "", false)
        .unwrap();
    let live = live_path(&store);
    drop(store);
    std::fs::create_dir_all(live.parent().unwrap().join("refs")).unwrap();
    let empty = Connection::open(&live).unwrap();
    empty.execute_batch("VACUUM").unwrap();
    drop(empty);
    assert!(std::fs::metadata(&live).unwrap().len() > 0);
    let resumed = crate::testing::config_store(&path).unwrap();
    assert_eq!(resumed.head().unwrap(), 1);
    assert_eq!(
        resumed.get(Kind::Setting, "server").unwrap().unwrap().spec["port"],
        8370
    );
    assert_eq!(head(&Connection::open(&path).unwrap()).unwrap(), 1);
    // An active handle must fail closed, never be unlinked and re-seeded.
    crate::testing::database_connection(&resumed)
        .pragma_update(None, "user_version", 0)
        .unwrap();
    assert!(crate::testing::config_store(&path).is_err());
    assert!(live.exists());
    drop(resumed);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn recovery_uses_native_ownership_not_stale_process_markers() {
    for kind in ["missing", "empty", "corrupt", "failed-check", "schema-empty"] {
        let (dir, path) = database_path(kind);
        let store = Arc::new(crate::testing::config_store(&path).unwrap());
        store
            .import_yaml("server: {port: 8381}\n", "test", "original state")
            .unwrap();
        let db = crate::store::credential_store::CredentialDb::initialize(store.clone()).unwrap();
        let raw = b"{\n \"type\":\"private\", \"opaque\":{\"keep\":[1,2]}\n}\n";
        db.save(&db.auth_dir().join("raw.json"), raw).unwrap();
        let cache = db.auth_dir();
        let live = live_path(&store);
        drop((db, store));
        std::fs::remove_dir_all(cache).unwrap();
        let refs = live.parent().unwrap().join("refs");
        std::fs::create_dir_all(&refs).unwrap();
        // A PID can still exist after its former ownership has ended or been reused.
        std::fs::write(refs.join(std::process::id().to_string()), b"").unwrap();
        match kind {
            "missing" => {}
            "empty" => std::fs::write(&live, b"").unwrap(),
            "corrupt" => std::fs::write(&live, b"not a SQLite database").unwrap(),
            // A newer version would be refused if the failed check did not come first.
            "failed-check" => {
                let damaged = Connection::open(&live).unwrap();
                damaged
                    .execute_batch(
                        "PRAGMA ignore_check_constraints=ON; CREATE TABLE t(x CHECK(x > 0)); INSERT INTO t VALUES (0);",
                    )
                    .unwrap();
                damaged.pragma_update(None, "user_version", SCHEMA_VERSION + 1).unwrap();
                damaged.close().unwrap();
            }
            _ => {
                let empty = Connection::open(&live).unwrap();
                empty.pragma_update(None, "user_version", SCHEMA_VERSION).unwrap();
                empty.close().unwrap();
            }
        }
        let recovered = Arc::new(crate::testing::config_store(&path).unwrap());
        assert_eq!(recovered.head().unwrap(), 1, "{kind}");
        assert_eq!(recovered.load().unwrap().config.port, 8381, "{kind}");
        assert_eq!(recovered.revisions(10, None).unwrap()[0].message, "original state");
        let db = crate::store::credential_store::CredentialDb::initialize(recovered.clone()).unwrap();
        assert_eq!(db.read(&db.auth_dir().join("raw.json")).unwrap().unwrap(), raw);
        assert_eq!(std::fs::read(db.auth_dir().join("raw.json")).unwrap(), raw);
        drop((db, recovered));
        assert!(
            !live.exists(),
            "a stale PID marker must not prevent settled cleanup: {kind}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn recovery_preserves_newer_schemas_even_without_known_tables() {
    for known_tables in [false, true] {
        let (dir, path) = database_path("future-schema");
        let store = crate::testing::config_store(&path).unwrap();
        store
            .import_yaml("server: {port: 8382}\n", "test", "published")
            .unwrap();
        let live = live_path(&store);
        drop(store);
        std::fs::create_dir_all(live.parent().unwrap()).unwrap();
        let future = Connection::open(&live).unwrap();
        if known_tables {
            future.execute_batch(SCHEMA).unwrap();
        }
        future
            .execute_batch(
                "CREATE TABLE future_payload(value TEXT); INSERT INTO future_payload VALUES ('keep future data');",
            )
            .unwrap();
        future.pragma_update(None, "user_version", SCHEMA_VERSION + 1).unwrap();
        future.close().unwrap();
        let before_live = std::fs::read(&live).unwrap();
        let before_published = std::fs::read(&path).unwrap();
        let error = crate::testing::config_store(&path)
            .err()
            .expect("unsupported state must not cold-fallback");
        assert!(error.to_string().contains("not supported"), "{error}");
        assert_eq!(
            std::fs::read(&live).unwrap(),
            before_live,
            "newer checkpoint must not be erased"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before_published);
        std::fs::remove_file(&live).unwrap();
        let repaired = crate::testing::config_store(&path).unwrap();
        assert_eq!(
            repaired.load().unwrap().config.port,
            8382,
            "failed startup releases ownership"
        );
        drop(repaired);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn recovery_keeps_an_initialized_empty_checkpoint() {
    let (dir, path) = database_path("initialized-empty");
    let store = crate::testing::config_store(&path).unwrap();
    store
        .import_yaml("server: {port: 8383}\n", "test", "before empty")
        .unwrap();
    let live = live_path(&store);
    let blocked = crate::testing::block_publication(&path);
    assert!(
        store
            .replace(Vec::new(), "test", "empty but initialized", false)
            .is_err()
    );
    drop(blocked);
    assert_eq!(head(&Connection::open(&path).unwrap()).unwrap(), 1);
    drop(store);
    assert!(live.exists());
    let resumed = crate::testing::config_store(&path).unwrap();
    assert_eq!(resumed.head().unwrap(), 2);
    assert!(!resumed.is_empty(), "empty imported state is still initialized");
    assert_eq!(
        resumed.load().unwrap().config.port,
        ck_config::DEFAULT_PORT,
        "do not resurrect the older published setting"
    );
    assert_eq!(
        head(&Connection::open(&path).unwrap()).unwrap(),
        2,
        "republished before readiness"
    );
    drop(resumed);
    assert!(!live.exists());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn databases_sharing_a_temporary_namespace_publish_independently() {
    let (dir, first_path) = database_path("independent");
    let second_path = dir.join("second.db");
    let first = std::sync::Arc::new(crate::testing::config_store(&first_path).unwrap());
    let second = crate::testing::config_store(&second_path).unwrap();
    assert_eq!(
        live_path(&first).parent().unwrap().parent(),
        live_path(&second).parent().unwrap().parent(),
        "both workspaces live in one temporary namespace"
    );
    // The same database still admits exactly one owner.
    let error = crate::testing::config_store(&first_path)
        .err()
        .expect("a second owner of the same database");
    assert!(error.to_string().contains("already owned"), "{error}");

    // Holding the first database's owner gate must not stall the second's publication:
    // no lock spans databases.
    let (held, ready) = std::sync::mpsc::channel();
    let (release, gate) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn({
        let first = first.clone();
        move || {
            let _gate = first.writer().unwrap();
            held.send(()).unwrap();
            let _ = gate.recv_timeout(std::time::Duration::from_secs(60));
        }
    });
    ready.recv().unwrap();
    let (done, finished) = std::sync::mpsc::channel();
    let writer = std::thread::spawn(move || {
        let committed = second.commit(&[put("setting", "server", json!({"port": 8371}))], "t", "", false);
        done.send(committed.map(|c| c.rev).map_err(|e| e.to_string())).unwrap();
        second
    });
    let outcome = finished.recv_timeout(std::time::Duration::from_secs(5));
    release.send(()).unwrap();
    holder.join().unwrap();
    let second = writer.join().unwrap();
    assert_eq!(
        outcome.expect("another database's owner gate stalled this publication"),
        Ok(1)
    );
    let published = crate::testing::existing_config_store(&dir.join("copy.db"));
    assert!(published.is_err(), "no copy exists yet");
    std::fs::copy(&second_path, dir.join("copy.db")).unwrap();
    let copy = crate::testing::existing_config_store(&dir.join("copy.db")).unwrap();
    assert_eq!(copy.load().unwrap().config.port, 8371);
    first
        .commit(&[put("setting", "server", json!({"port": 8372}))], "t", "", false)
        .unwrap();
    assert_eq!(first.load().unwrap().config.port, 8372);
    drop((copy, second, first));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn initializing_another_database_does_not_sweep_other_namespaces() {
    let (dir, path) = database_path("sweep");
    let store = crate::testing::config_store(&path).unwrap();
    let live = live_path(&store);
    let root = live.parent().unwrap().parent().unwrap();
    let stale = root.join(format!("{:064x}", uuid::Uuid::new_v4().as_u128()));
    std::fs::create_dir_all(stale.join("refs")).unwrap();
    std::fs::write(stale.join("refs/0"), b"").unwrap();
    std::fs::write(stale.join("live.db"), b"abandoned").unwrap();
    std::fs::remove_file(&path).unwrap();
    let another_path = dir.join("another.db");
    let another = crate::testing::config_store(&another_path).unwrap();
    assert_eq!(std::fs::read(stale.join("live.db")).unwrap(), b"abandoned");
    assert!(
        live.exists(),
        "a missing snapshot is not permission to delete an active live database"
    );
    store
        .commit(&[put("setting", "server", json!({"port":8360}))], "t", "", false)
        .unwrap();
    assert!(path.exists());
    drop(another);
    drop(store);
    std::fs::remove_dir_all(stale).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}
