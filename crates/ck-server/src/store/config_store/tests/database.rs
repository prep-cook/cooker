use super::*;

mod opening;
mod ownership;
mod recovery;

fn database_path(name: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!("cooker-config-{name}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("cooker.db");
    (dir, path)
}

fn live_path(store: &ConfigStore) -> PathBuf {
    store.working_directory().unwrap().join("live.db")
}

#[test]
fn committed_queries_need_neither_working_nor_published_storage() {
    let (dir, path) = database_path("queries-without-storage");
    let store = crate::testing::config_store(&path).unwrap();
    store
        .import_yaml("server: {port: 8700}\n", "test", "memory queries")
        .unwrap();
    let committed = store.load().unwrap();
    let live = live_path(&store);
    let displaced = live.with_extension("displaced");
    std::fs::rename(&live, &displaced).unwrap();
    assert_eq!(store.snapshot().1, committed.resources);
    assert_eq!(store.load().unwrap().rev, committed.rev);
    assert_eq!(store.load().unwrap().resources, committed.resources);
    assert!(!live.exists(), "a read must not create an empty working database");
    std::fs::rename(displaced, live).unwrap();
    let displaced = path.with_extension("displaced");
    std::fs::rename(&path, &displaced).unwrap();
    assert_eq!(store.head().unwrap(), committed.rev);
    assert_eq!(store.revisions(10, None).unwrap()[0].rev, committed.rev);
    assert_eq!(store.get(Kind::Setting, "server").unwrap().unwrap().spec["port"], 8700);
    assert_eq!(store.load().unwrap().resources, committed.resources);
    std::fs::rename(displaced, path).unwrap();
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn same_size_same_time_replacement_is_not_an_online_command() {
    let (dir, path) = database_path("replacement-identity");
    let store = crate::testing::config_store(&path).unwrap();
    store
        .commit(&[put("setting", "server", json!({"port": 8701}))], "test", "", false)
        .unwrap();
    let external = crate::testing::config_store(&dir.join("external.db")).unwrap();
    external
        .commit(&[put("setting", "server", json!({"port": 8702}))], "test", "", false)
        .unwrap();
    let before = std::fs::metadata(&path).unwrap();
    std::fs::copy(external.path().unwrap(), dir.join("incoming.db")).unwrap();
    std::fs::rename(dir.join("incoming.db"), &path).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(before.modified().unwrap()))
        .unwrap();
    assert_eq!(std::fs::metadata(&path).unwrap().len(), before.len());
    assert_eq!(store.load().unwrap().config.port, 8701);
    store
        .commit(
            &[put("setting", "routing", json!({"strategy": "fill-first"}))],
            "test",
            "",
            false,
        )
        .unwrap();
    let copy = dir.join("copy.db");
    std::fs::copy(&path, &copy).unwrap();
    let recovered = crate::testing::config_store(&copy).unwrap();
    assert_eq!(
        recovered.load().unwrap().config.port,
        8701,
        "a legitimate write must not import the replacement"
    );
    drop((external, recovered, store));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn identical_snapshot_bytes_do_not_reload_even_when_the_file_is_replaced() {
    let (dir, path) = database_path("identical-bytes");
    let store = crate::testing::config_store(&path).unwrap();
    let accepted = store.load().unwrap();
    let copy = dir.join("replacement.db");
    std::fs::copy(&path, &copy).unwrap();
    std::fs::rename(copy, &path).unwrap();
    let live = live_path(&store);
    let displaced = live.with_extension("displaced");
    std::fs::rename(&live, &displaced).unwrap();
    assert_eq!(store.load().unwrap().resources, accepted.resources);
    assert_eq!(store.head().unwrap(), accepted.rev);
    std::fs::rename(displaced, live).unwrap();
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn replaced_or_invalid_published_bytes_do_not_change_accepted_state() {
    let (dir, path) = database_path("ignore-replacement");
    let store = crate::testing::config_store(&path).unwrap();
    store
        .commit(&[put("setting", "server", json!({"port": 8711}))], "test", "", false)
        .unwrap();
    let live = live_path(&store);
    let replacement = crate::testing::config_store(&dir.join("replacement.db")).unwrap();
    replacement
        .commit(&[put("setting", "server", json!({"port": 8712}))], "test", "", false)
        .unwrap();
    let valid = std::fs::read(replacement.path().unwrap()).unwrap();
    let previous_live = std::fs::read(&live).unwrap();
    for bytes in [valid.as_slice(), b"not SQLite".as_slice(), b"".as_slice()] {
        std::fs::write(dir.join("incoming.db"), bytes).unwrap();
        std::fs::rename(dir.join("incoming.db"), &path).unwrap();
        assert_eq!(store.load().unwrap().config.port, 8711);
        assert_eq!(
            std::fs::read(&live).unwrap(),
            previous_live,
            "out-of-band input destroyed working state"
        );
    }
    store
        .commit(
            &[put("setting", "routing", json!({"strategy": "fill-first"}))],
            "test",
            "",
            false,
        )
        .unwrap();
    let copy = dir.join("copy.db");
    std::fs::copy(&path, &copy).unwrap();
    let recovered = crate::testing::config_store(&copy).unwrap();
    assert_eq!(recovered.load().unwrap().config.port, 8711);
    drop((replacement, recovered, store));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn published_main_file_is_a_standalone_backup_after_each_commit() {
    let (dir, path) = database_path("published");
    let store = crate::testing::config_store(&path).unwrap();
    for port in [8101, 8102] {
        store
            .commit(&[put("setting", "server", json!({"port": port}))], "t", "", false)
            .unwrap();
        let copy = dir.join(format!("copy-{port}.db"));
        std::fs::copy(&path, &copy).unwrap();
        let bytes = std::fs::read(&copy).unwrap();
        assert_eq!(&bytes[18..20], &[1, 1], "published backups must not depend on WAL");
        let copied = crate::testing::existing_config_store(&copy).unwrap();
        assert_eq!(copied.get(Kind::Setting, "server").unwrap().unwrap().spec["port"], port);
    }
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn uncheckpointed_wal_is_preserved_in_the_published_backup() {
    let (dir, path) = database_path("wal");
    let writer = Connection::open(&path).unwrap();
    writer.execute_batch(SCHEMA).unwrap();
    writer.pragma_update(None, "user_version", SCHEMA_VERSION).unwrap();
    writer.pragma_update(None, "journal_mode", "WAL").unwrap();
    writer
        .set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .unwrap();
    writer
        .execute_batch(
            "INSERT INTO revision VALUES (1, '2026-01-01', 'test', '', '');
        INSERT INTO resource(kind, id, spec, rev, created_rev)
        VALUES ('setting', 'server', '{\"port\":8123}', 1, 1);",
        )
        .unwrap();
    drop(writer);
    assert!(dir.join("cooker.db-wal").exists());
    let store = crate::testing::config_store(&path).unwrap();
    let copy = dir.join("restored.db");
    std::fs::copy(&path, &copy).unwrap();
    assert_eq!(&std::fs::read(&copy).unwrap()[18..20], &[1, 1]);
    let restored = crate::testing::existing_config_store(&copy).unwrap();
    assert_eq!(
        restored.get(Kind::Setting, "server").unwrap().unwrap().spec["port"],
        8123
    );
    assert!(!dir.join("cooker.db-wal").exists());
    assert!(!dir.join("cooker.db-shm").exists());
    drop(restored);
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn wal_conflict_preserves_sidecars_and_recovers_opaque_state_after_close() {
    let (dir, path) = database_path("active-wal");
    let yaml = "server: {port: 8124}\nrequests: {payload: {default: [{models: [{name: m}], params: {ratio: 1.50}}]}}\n";
    let expected = resources::import_yaml(yaml, &[]).unwrap();
    let writer = Connection::open(&path).unwrap();
    writer.execute_batch(SCHEMA).unwrap();
    writer.pragma_update(None, "user_version", SCHEMA_VERSION).unwrap();
    writer.pragma_update(None, "journal_mode", "WAL").unwrap();
    writer.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    writer
        .set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .unwrap();
    writer
        .execute_batch("BEGIN IMMEDIATE; INSERT INTO revision VALUES (1, '2026-01-01', 'writer', 'WAL state', '');")
        .unwrap();
    for resource in &expected {
        writer
            .execute(
                "INSERT INTO resource(kind,id,ord,spec,description,rev,created_rev) VALUES (?1,?2,?3,?4,?5,1,1)",
                params![
                    resource.kind.name(),
                    resource.id,
                    resource.ord,
                    serde_json::to_string(&resource.spec).unwrap(),
                    resource.description
                ],
            )
            .unwrap();
    }
    let raw = b"{\n \"type\":\"private\", \"opaque\":{\"ratio\":1.50,\"keep\":[1,2]}\n}\n";
    writer
        .execute(
            "INSERT INTO credential_document(name,bytes,rev) VALUES ('local:private.json',?1,7)",
            [raw.as_slice()],
        )
        .unwrap();
    writer.execute_batch("COMMIT; BEGIN;").unwrap();
    assert_eq!(head(&writer).unwrap(), 1); // Keep the real WAL reader transaction open.
    let wal = dir.join("cooker.db-wal");
    let shm = dir.join("cooker.db-shm");
    let before_wal = std::fs::read(&wal).unwrap();
    let before_main = std::fs::read(&path).unwrap();
    let error = crate::testing::config_store(&path)
        .err()
        .expect("an active WAL user must block conversion");
    assert!(error.to_string().contains("close WAL users"), "{error}");
    assert_eq!(std::fs::read(&path).unwrap(), before_main);
    assert_eq!(std::fs::read(&wal).unwrap(), before_wal);
    assert!(shm.exists(), "failed bootstrap must not delete an active sidecar");
    assert_eq!(head(&writer).unwrap(), 1);
    writer.execute_batch("ROLLBACK").unwrap();
    writer.close().unwrap();
    assert!(wal.exists(), "committed writer state still needs WAL recovery");
    let store = Arc::new(crate::testing::config_store(&path).unwrap());
    assert_eq!(store.load().unwrap().config.port, 8124);
    for resource in expected {
        let actual = store.get(resource.kind, &resource.id).unwrap().unwrap();
        assert_eq!(actual.ord, resource.ord);
        assert_eq!(actual.spec, resource.spec);
        assert_eq!((actual.rev, actual.created_rev), (1, 1));
    }
    assert!(!wal.exists() && !shm.exists());
    let copy = dir.join("only-published.db");
    std::fs::copy(&path, &copy).unwrap();
    assert_eq!(&std::fs::read(&copy).unwrap()[18..20], &[1, 1]);
    let restored = Arc::new(crate::testing::config_store(&copy).unwrap());
    let db = crate::store::credential_store::CredentialDb::initialize(restored.clone()).unwrap();
    assert_eq!(db.read(&db.auth_dir().join("private.json")).unwrap().unwrap(), raw);
    let conn = crate::testing::database_connection(&restored);
    assert_eq!(
        conn.query_row(
            "SELECT rev FROM credential_document WHERE name='local:private.json'",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        7
    );
    drop(conn);
    drop((db, restored, store));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn publication_does_not_change_an_already_open_raw_copy() {
    use std::io::Read as _;
    let (dir, path) = database_path("open-copy");
    let store = crate::testing::config_store(&path).unwrap();
    store
        .commit(&[put("setting", "server", json!({"port":8001}))], "t", "", false)
        .unwrap();
    let mut copying = std::fs::File::open(&path).unwrap();
    store
        .commit(&[put("setting", "server", json!({"port":8002}))], "t", "", false)
        .unwrap();
    let mut bytes = Vec::new();
    copying.read_to_end(&mut bytes).unwrap();
    let copy = dir.join("copy.db");
    std::fs::write(&copy, bytes).unwrap();
    let old = crate::testing::existing_config_store(&copy).unwrap();
    assert_eq!(old.get(Kind::Setting, "server").unwrap().unwrap().spec["port"], 8001);
    assert_eq!(store.get(Kind::Setting, "server").unwrap().unwrap().spec["port"], 8002);
    drop(old);
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn raw_copies_remain_consistent_during_concurrent_commits() {
    let (dir, path) = database_path("copy-race");
    let store = std::sync::Arc::new(crate::testing::config_store(&path).unwrap());
    store
        .commit(&[put("setting", "server", json!({"port":8200}))], "t", "", false)
        .unwrap();
    let second = store.clone();
    let start = std::sync::Arc::new(std::sync::Barrier::new(2));
    let other_start = start.clone();
    let writer = std::thread::spawn(move || {
        other_start.wait();
        for port in 8201..8211 {
            second
                .commit(&[put("setting", "server", json!({"port":port}))], "t", "", false)
                .unwrap();
        }
    });
    start.wait();
    let copy = dir.join("copy.db");
    loop {
        std::fs::copy(&path, &copy).unwrap();
        let copied = Connection::open(&copy).unwrap();
        assert_eq!(
            copied
                .pragma_query_value(None, "integrity_check", |row| row.get::<_, String>(0))
                .unwrap(),
            "ok"
        );
        let spec: String = copied
            .query_row("SELECT spec FROM resource WHERE id='server'", [], |row| row.get(0))
            .unwrap();
        let port = serde_json::from_str::<Json>(&spec).unwrap()["port"].as_u64().unwrap();
        assert!((8200..8211).contains(&port));
        if writer.is_finished() {
            break;
        }
    }
    writer.join().unwrap();
    assert_eq!(head(&Connection::open(&path).unwrap()).unwrap(), store.head().unwrap());
    assert_eq!(store.get(Kind::Setting, "server").unwrap().unwrap().spec["port"], 8210);
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn resume_republishes_a_live_commit_whose_publication_failed() {
    let (dir, path) = database_path("resume");
    let store = crate::testing::config_store(&path).unwrap();
    store
        .commit(&[put("setting", "server", json!({"port":8301}))], "t", "", false)
        .unwrap();
    let blocked = crate::testing::block_publication(&path);
    assert!(
        store
            .commit(&[put("setting", "server", json!({"port":8302}))], "t", "", false)
            .is_err()
    );
    drop(blocked);
    assert_eq!(head(&Connection::open(&path).unwrap()).unwrap(), 1);
    let live = live_path(&store);
    // Resume is a last-owner exit followed by a new owner, not a concurrent opener.
    // An unresolved checkpoint must survive that exit without fixture copies.
    drop(store);
    assert!(live.exists());
    let resumed = crate::testing::config_store(&path).unwrap();
    assert_eq!(
        resumed.get(Kind::Setting, "server").unwrap().unwrap().spec["port"],
        8302
    );
    assert_eq!(head(&Connection::open(&path).unwrap()).unwrap(), 2);
    assert_eq!(live_path(&resumed), live);
    drop(resumed);
    assert!(!live.parent().unwrap().exists());
    assert!(
        !std::fs::read_dir(&dir)
            .unwrap()
            .any(|entry| entry.unwrap().file_name().to_string_lossy().ends_with(".tmp"))
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn failed_publication_can_be_retried_without_a_new_revision() {
    let (dir, path) = database_path("retry-publication");
    let store = crate::testing::config_store(&path).unwrap();
    let op = put("setting", "server", json!({"port":8340}));
    let blocked = crate::testing::block_publication(&path);
    assert!(store.commit(std::slice::from_ref(&op), "t", "", false).is_err());
    drop(blocked);
    assert!(!store.commit(&[op], "t", "", false).unwrap().written);
    assert_eq!(head(&Connection::open(&path).unwrap()).unwrap(), 1);
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn exclusive_owner_is_process_safe_and_released_after_shutdown() {
    const TEST: &str =
        "store::config_store::tests::database::exclusive_owner_is_process_safe_and_released_after_shutdown";
    const PATH: &str = "CK_TEST_OWNER_PATH";
    const PHASE: &str = "CK_TEST_OWNER_PHASE";
    if let Some(path) = std::env::var_os(PATH) {
        let path = PathBuf::from(path);
        let phase = std::env::var(PHASE).unwrap();
        let opened = ConfigStore::open_in(&path, true, path.parent().unwrap().join(format!("child-{phase}")));
        if phase == "owned" {
            let error = opened
                .err()
                .expect("a different process must not acquire an active owner");
            assert!(error.to_string().contains("already owned"), "{error}");
        } else {
            let store = opened.unwrap();
            assert_eq!(store.head().unwrap(), 1);
            assert_eq!(store.load().unwrap().config.port, 8357);
            store
                .commit(&[put("setting", "server", json!({"port": 8358}))], "child", "", false)
                .unwrap();
        }
        return;
    }
    let (dir, path) = database_path("exclusive-processes");
    let store = crate::testing::config_store(&path).unwrap();
    store
        .commit(&[put("setting", "server", json!({"port": 8357}))], "t", "", false)
        .unwrap();
    let child = |phase| {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(PATH, &path)
            .env(PHASE, phase)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
    };
    child("owned");
    assert_eq!(store.head().unwrap(), 1);
    drop(store);
    child("released");
    let final_store = crate::testing::config_store(&path).unwrap();
    assert_eq!(final_store.head().unwrap(), 2);
    assert_eq!(final_store.load().unwrap().config.port, 8358);
    drop(final_store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn restart_reclaims_only_owned_snapshots() {
    // Recreate the exact file that a kill before the rename would leave.
    fn abandoned(destination: &Path) -> PathBuf {
        let mut name = PathBuf::new();
        let result = ck_utils::config_db::install(
            destination,
            |temporary| {
                name = temporary.to_owned();
                anyhow::bail!("interrupted")
            },
            || {},
        );
        assert!(result.is_err());
        std::fs::write(&name, b"snapshot").unwrap();
        name
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cooker.db");
    let store = crate::testing::config_store(&path).unwrap();
    let snapshot = abandoned(&path);
    let checkpoint = abandoned(&live_path(&store));
    let other = abandoned(&dir.path().join("other.db"));
    let similar = snapshot.with_extension("tmp.bak");
    std::fs::write(&similar, b"other").unwrap();
    assert!(crate::testing::existing_config_store(&path).is_err());
    assert!(snapshot.exists() && checkpoint.exists());
    store.disk.as_ref().unwrap().recovery(true);
    drop(store);
    let _reopened = crate::testing::existing_config_store(&path).unwrap();
    assert!(!snapshot.exists() && !checkpoint.exists());
    assert!(other.exists() && similar.exists());
}
