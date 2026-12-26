//! Passkey rows: their limits, their revision, their counter, what a failed publication leaves, and that they
//! travel with the database only.
use super::*;
use ck_utils::config_db::installation::{self, Stage};

fn directory(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("cooker-passkeys-{name}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn passkey(rp_id: &str, credential: u8) -> NewPasskey {
    NewPasskey {
        rp_id: rp_id.into(),
        credential_id: vec![credential, 0, 0xff],
        user_handle: vec![7; 32],
        label: format!("laptop {credential}"),
        record_version: 1,
        record: r#"{"counter":0}"#.into(),
    }
}

/// The status and code of a refusal; `Passkey` has no `Debug` for `unwrap_err`.
fn refused<T>(result: Result<T, CommitError>) -> (u16, &'static str) {
    let error = result.err().expect("a refusal");
    (error.status, error.code)
}

#[test]
fn a_full_store_takes_another_passkey_only_after_a_deletion() {
    let store = ConfigStore::memory();
    for credential in 0..16 {
        store.add_passkey(passkey("a.example", credential)).unwrap();
    }
    let held = store.passkeys();
    assert_eq!(held.len(), 16);
    // The limit is for the store, not for each host name.
    let other = || passkey("b.example", 16);
    assert_eq!(refused(store.add_passkey(other())), (409, "passkey_limit"));
    assert!(store.passkeys() == held);
    store.delete_passkey(&held[0].id, held[0].rev).unwrap();
    store.add_passkey(other()).unwrap();
    assert_eq!(store.passkeys().len(), 16);
}

#[test]
fn a_credential_is_enrolled_once_for_each_host_name() {
    let store = ConfigStore::memory();
    let first = store.add_passkey(passkey("a.example", 1)).unwrap();
    assert_eq!(
        refused(store.add_passkey(passkey("a.example", 1))),
        (409, "passkey_exists")
    );
    assert!(store.passkeys() == [first]);
    store.add_passkey(passkey("b.example", 1)).unwrap();
    store.add_passkey(passkey("a.example", 2)).unwrap();
    assert_eq!(store.passkeys().len(), 3);
}

#[test]
fn the_database_itself_refuses_a_second_row_of_a_credential() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(SCHEMA).unwrap();
    let insert = |id: &str, rp_id: &str| {
        conn.execute(
            "INSERT INTO dashboard_passkey VALUES (?1,?2,x'01',x'07','laptop',1,'{}','2026-01-01T00:00:00Z',1)",
            [id, rp_id],
        )
    };
    insert("one", "a.example").unwrap();
    insert("two", "b.example").unwrap();
    let error = insert("three", "a.example").unwrap_err();
    assert_eq!(
        error.sqlite_error_code(),
        Some(rusqlite::ErrorCode::ConstraintViolation)
    );
}

#[test]
fn a_change_needs_the_current_revision() {
    let store = ConfigStore::memory();
    let added = store.add_passkey(passkey("a.example", 1)).unwrap();
    assert_eq!(added.rev, 1);
    assert_eq!(
        refused(store.update_passkey(&added.id, 2, 1, counted(1))),
        (412, "precondition_failed")
    );
    assert_eq!(
        refused(store.delete_passkey(&added.id, 2)),
        (412, "precondition_failed")
    );
    assert!(store.passkeys() == [added.clone()]);
    store.delete_passkey(&added.id, 1).unwrap();
    assert!(store.passkeys().is_empty());
    assert_eq!(refused(store.delete_passkey(&added.id, 1)), (404, "not_found"));
    assert_eq!(
        refused(store.update_passkey(&added.id, 1, 1, counted(1))),
        (404, "not_found")
    );
}

fn counted(counter: u32) -> String {
    format!(r#"{{"counter":{counter}}}"#)
}

#[test]
fn a_new_counter_leaves_the_revision_and_only_rises() {
    let store = ConfigStore::memory();
    let added = store.add_passkey(passkey("a.example", 1)).unwrap();
    // An authenticator that does not count sends 0 each time.
    store.update_passkey(&added.id, 1, 1, counted(0)).unwrap();
    let updated = store.update_passkey(&added.id, 1, 2, counted(7)).unwrap();
    assert_eq!((updated.rev, updated.record_version), (1, 2));
    assert_eq!(updated.record, counted(7));
    for stale in [counted(7), counted(6), counted(0), "{}".to_owned(), "?".to_owned()] {
        assert_eq!(
            refused(store.update_passkey(&added.id, 1, 2, stale)),
            (412, "precondition_failed")
        );
    }
    assert!(store.passkeys() == [updated]);
    store.update_passkey(&added.id, 1, 2, counted(8)).unwrap();
}

#[test]
fn a_label_that_holds_a_secret_is_refused() {
    let store = ConfigStore::memory();
    let mut new = passkey("a.example", 1);
    // Assembled so that no source file holds one.
    new.label = format!("sk-{}", "0a1b2c3d".repeat(4));
    assert_eq!(refused(store.add_passkey(new)), (400, "sensitive_value"));
    assert!(store.passkeys().is_empty());
}

#[test]
fn a_failed_publication_leaves_the_old_state() {
    for checkpoint in [true, false] {
        let dir = directory("fault");
        let path = dir.join("cooker.db");
        let store = crate::testing::config_store(&path).unwrap();
        store.add_passkey(passkey("a.example", 1)).unwrap();
        let held = store.passkeys();
        let published = std::fs::read(&path).unwrap();
        let destination = if checkpoint {
            PathBuf::from(store.conn().unwrap().path().unwrap())
        } else {
            store.path().unwrap().to_owned()
        };
        let fault = installation::once(&destination, Stage::BeforeReplace, || {
            Err(std::io::Error::other("fixture storage fault"))
        });
        assert_eq!(
            refused(store.add_passkey(passkey("a.example", 2))),
            (500, "store_failed")
        );
        drop(fault);
        assert!(store.passkeys() == held, "checkpoint fault: {checkpoint}");
        assert!(std::fs::read(&path).unwrap() == published);
        // With the checkpoint replaced, the retry first completes the write that failed.
        let retry = store.add_passkey(passkey("a.example", 2));
        if checkpoint {
            assert!(retry.is_ok());
        } else {
            assert_eq!(refused(retry), (409, "passkey_exists"));
        }
        assert_eq!(store.passkeys().len(), 2);
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn a_restart_and_a_restored_backup_hold_the_same_passkeys() {
    let dir = directory("backup");
    let path = dir.join("cooker.db");
    let store = crate::testing::config_store(&path).unwrap();
    let first = store.add_passkey(passkey("a.example", 1)).unwrap();
    let second = store.add_passkey(passkey("b.example", 1)).unwrap();
    store
        .update_passkey(&first.id, 1, 2, r#"{"counter":9}"#.into())
        .unwrap();
    let held = store.passkeys();
    let backup = dir.join("backup.db");
    store.backup(&backup).unwrap();
    store.delete_passkey(&first.id, 1).unwrap();
    drop(store);

    let restarted = crate::testing::existing_config_store(&path).unwrap();
    assert!(restarted.passkeys() == [second]);
    drop(restarted);
    std::fs::copy(&backup, &path).unwrap();
    let restored = crate::testing::existing_config_store(&path).unwrap();
    assert!(restored.passkeys() == held);
    drop(restored);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn configuration_revisions_exports_and_imports_leave_passkeys_out() {
    let store = ConfigStore::memory();
    store.import_yaml("server: {port: 8350}\n", "test", "").unwrap();
    let before = store.load().unwrap();
    let export = |store: &ConfigStore| {
        let (rev, resources) = store.snapshot().unwrap();
        resources::export_json(rev, &resources, true).to_string()
    };
    let exported = export(&store);
    store.add_passkey(passkey("a.example", 1)).unwrap();
    let held = store.passkeys();
    let after = store.load().unwrap();
    assert_eq!((after.rev, after.digest), (before.rev, before.digest));
    assert_eq!(store.revisions(10, None).unwrap().len(), 1);
    assert_eq!(export(&store), exported);

    store.import_yaml("server: {port: 8351}\n", "test", "").unwrap();
    assert!(store.passkeys() == held);
    let first = store.state_at(1).unwrap();
    assert!(store.replace(first, "test", "restore", false).unwrap().written);
    assert!(store.passkeys() == held);

    let copy = ConfigStore::memory();
    let resources = resources::import_json(&export(&store)).unwrap();
    copy.replace(resources, "test", "", false).unwrap();
    assert!(copy.passkeys().is_empty());
}
