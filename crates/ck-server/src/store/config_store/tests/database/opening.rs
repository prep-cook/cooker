//! Schema checks and permissions on open.

use super::*;

#[test]
fn opening_fresh_databases_serializes_schema_creation() {
    let (dir, path) = database_path("race");
    let start = std::sync::Arc::new(std::sync::Barrier::new(4));
    let workers: Vec<_> = (0..4)
        .map(|_| {
            let path = path.clone();
            let start = start.clone();
            std::thread::spawn(move || {
                start.wait();
                ConfigStore::open(&path)
            })
        })
        .collect();
    let mut stores = Vec::new();
    for worker in workers {
        match worker.join().unwrap() {
            Ok(store) => stores.push(store),
            Err(error) => assert!(error.to_string().contains("already owned"), "{error}"),
        }
    }
    assert_eq!(stores.len(), 1, "only the admitted owner creates the schema");
    let conn = crate::testing::database_connection(&stores[0]);
    assert_eq!(user_version(&conn).unwrap(), 8);
    assert!(
        conn.prepare("SELECT kind, id, rev FROM change INDEXED BY change_resource_rev")
            .is_ok()
    );
    let live = PathBuf::from(conn.path().unwrap());
    assert!(live.starts_with(path.parent().unwrap().canonicalize().unwrap().join(".cooker-work")));
    assert_ne!(live, path);
    assert_eq!(live.file_name().unwrap(), "live.db");
    assert_eq!(
        conn.pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))
            .unwrap(),
        "delete"
    );
    drop(conn);
    let working_dir = live.parent().unwrap();
    drop(stores);
    assert!(
        !working_dir.exists(),
        "the admitted owner removes its settled workspace on exit"
    );
    // Exclusive ownership replaced the shared SQL coordinator: the namespace keeps
    // no global coordination database beside the per-database workspaces.
    assert!(!working_dir.parent().unwrap().join("coordination.db").exists());
    assert!(!dir.join("cooker.db-wal").exists());
    assert!(!dir.join("cooker.db-shm").exists());
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn a_new_database_below_a_link_works_beside_the_resolved_path() {
    let (dir, _) = database_path("linked");
    let real = dir.join("real");
    std::fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, dir.join("link")).unwrap();
    let store = ConfigStore::open(&dir.join("link/cooker.db")).unwrap();
    // The store's own record: SQLite resolves links in the paths it reports.
    let working = store.working_directory().unwrap();
    let beside = real.canonicalize().unwrap().join(".cooker-work");
    assert!(working.starts_with(beside), "{}", working.display());
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn other_schema_versions_are_refused_and_left_unchanged() {
    for version in [0, 1, 3, 7, SCHEMA_VERSION + 1] {
        let (dir, path) = database_path("other-schema");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        conn.pragma_update(None, "user_version", version).unwrap();
        drop(conn);
        let before = std::fs::read(&path).unwrap();
        let files = || {
            let mut names: Vec<_> = std::fs::read_dir(&dir)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .filter(|name| name.to_string_lossy().starts_with("cooker.db"))
                .collect();
            names.sort();
            names
        };
        let listed = files();
        for create in [true, false] {
            let error = if create {
                crate::testing::config_store(&path)
            } else {
                crate::testing::existing_config_store(&path)
            }
            .err()
            .expect("another schema version must be refused");
            assert!(error.to_string().contains("not supported"), "{version}: {error}");
            assert_eq!(std::fs::read(&path).unwrap(), before, "{version}");
            assert_eq!(files(), listed, "{version}: no companion file appears");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// A rejected database is not touched: a WAL-mode file with an uncheckpointed write keeps its
/// bytes, mode and companion files, because the schema is checked before permissions or the
/// journal mode change.
#[cfg(unix)]
#[test]
fn a_rejected_wal_database_keeps_its_contents_mode_and_companions() {
    use std::os::unix::fs::PermissionsExt as _;
    for version in [1, SCHEMA_VERSION + 1] {
        let (origin_dir, origin) = database_path("rejected-wal-origin");
        let (dir, path) = database_path("rejected-wal");
        let conn = Connection::open(&origin).unwrap();
        let mode: String = conn
            .pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        conn.pragma_update(None, "user_version", version).unwrap();
        // Copy while the writer is open: the write is only in the -wal file, as after a crash.
        for suffix in ["", "-wal", "-shm"] {
            let mut from = origin.as_os_str().to_owned();
            from.push(suffix);
            let mut to = path.as_os_str().to_owned();
            to.push(suffix);
            std::fs::copy(&from, &to).unwrap();
            std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        drop(conn);
        std::fs::remove_dir_all(origin_dir).unwrap();
        let companion = |suffix: &str| {
            let mut name = path.as_os_str().to_owned();
            name.push(suffix);
            PathBuf::from(name)
        };
        let snapshot = || {
            ["", "-wal"].map(|suffix| {
                let file = companion(suffix);
                (
                    std::fs::read(&file).ok(),
                    std::fs::metadata(&file).ok().map(|m| m.permissions().mode() & 0o777),
                )
            })
        };
        assert!(
            snapshot()[1].0.as_ref().is_some_and(|wal| !wal.is_empty()),
            "the write is still in the -wal file"
        );
        let before = snapshot();
        for create in [true, false] {
            let error = if create {
                crate::testing::config_store(&path)
            } else {
                crate::testing::existing_config_store(&path)
            }
            .err()
            .expect("an unsupported schema must be refused");
            assert!(error.to_string().contains("not supported"), "{version}: {error}");
            assert_eq!(snapshot(), before, "{version}: contents and modes are unchanged");
            assert!(companion("-shm").exists(), "{version}: the -shm file stays");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn opening_tightens_snapshot_and_temporary_database_permissions() {
    use std::os::unix::fs::PermissionsExt as _;
    let (dir, path) = database_path("perms");
    let store = crate::testing::config_store(&path).unwrap();
    let live = live_path(&store);
    let image = std::fs::read(&live).unwrap();
    drop(store);
    // An unowned surviving image, not a second writer over an active owner's DB.
    std::fs::create_dir_all(live.parent().unwrap()).unwrap();
    std::fs::write(&live, image).unwrap();
    for file in [&path, &live] {
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    std::fs::set_permissions(live.parent().unwrap(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let store = Arc::new(crate::testing::existing_config_store(&path).unwrap());
    let another = store.clone();
    for file in [&path, &live] {
        assert_eq!(std::fs::metadata(file).unwrap().permissions().mode() & 0o777, 0o600);
    }
    assert_eq!(
        std::fs::metadata(live.parent().unwrap()).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let mut conn = crate::testing::database_connection(&store);
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
    tx.execute("INSERT INTO credential_cooldown VALUES ('permission-test', '{}')", [])
        .unwrap();
    let journal = live.with_file_name("live.db-journal");
    assert_eq!(std::fs::metadata(journal).unwrap().permissions().mode() & 0o777, 0o600);
    drop(tx);
    drop(conn);
    drop(another);
    assert!(
        live.exists(),
        "a second handle must not remove the first handle's database"
    );
    drop(store);
    assert!(!live.parent().unwrap().exists());
    std::fs::remove_dir_all(dir).unwrap();
}
