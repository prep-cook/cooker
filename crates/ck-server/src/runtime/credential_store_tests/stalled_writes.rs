//! What a stalled credential write blocks.

use super::*;

/// Runs `f` on its own thread; its result, or `None` while it is still running after
/// `wait`.
fn spawn_bounded<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> std::sync::mpsc::Receiver<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx
}

pub(super) const BOUND: Duration = Duration::from_secs(5);

pub(super) const BLOCKED: Duration = Duration::from_millis(300);

pub(super) fn stalled_store(name: &str, files: &[&str]) -> (std::path::PathBuf, Config, Arc<CredentialStore>) {
    let dir = std::env::temp_dir().join(format!("cooker-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for file in files {
        std::fs::write(dir.join(file), r#"{"type":"claude","access_token":"old"}"#).unwrap();
    }
    let mut cfg = Config::parse("").unwrap();
    cfg.auth_dir = dir.clone();
    let store = test_store(ck_provider::credentials::from_auth_dir(&cfg));
    (dir, cfg, store)
}

fn token_patch(token: &str) -> MetadataPatch {
    let mut patch = MetadataPatch::default();
    patch.set.insert("access_token".into(), token.into());
    patch
}

/// A snapshot and a selection of the credential other than `a.json` both proceed.
fn assert_reads_proceed(store: &Arc<CredentialStore>, leases: &mut Vec<Lease>, when: &str) {
    let reader = spawn_bounded({
        let store = store.clone();
        move || store.snapshot().len()
    });
    assert_eq!(reader.recv_timeout(BOUND).ok(), Some(2), "a snapshot {when}");
    let selector = spawn_bounded({
        let store = store.clone();
        move || select_excluding(&store, "claude", &["a.json"])
    });
    let lease = selector
        .recv_timeout(BOUND)
        .unwrap_or_else(|_| panic!("a selection {when}"));
    leases.push(lease.expect("b.json"));
}

/// A scan made now still reads A's old file, which is c4c1d43e's stale snapshot;
/// this reload carries what the write is about to publish, so the end state shows
/// which one landed last. It also read B before B's queued write. Nothing orders
/// that write against the reload once both are released, so the reload checks B
/// against the bytes it read, as every production reload does, and B's write
/// survives either order.
fn rescan_with_the_pending_write(
    store: &CredentialStore,
    cfg: &Config,
    dir: &Path,
) -> ck_provider::credentials::AuthScan {
    let backend = store.credential_backend();
    let mut rescan = backend.scan(cfg).unwrap();
    rescan.read.remove(&dir.join("a.json")).expect("the scan read A");
    assert!(rescan.read.contains_key(&dir.join("b.json")), "the scan read B");
    let in_scan = rescan.credentials.iter_mut().find(|c| c.id == "a.json").unwrap();
    in_scan.metadata.insert("access_token".into(), "new".into());
    in_scan.metadata.insert("reloaded".into(), true.into());
    rescan
}

/// Go 8a01bc02 (`TestManagerBlockedSaveAllowsUnrelatedCredential`,
/// `TestManagerBlockedSaveSerializesLoad`): while a refresh commit's file write is
/// stalled on disk, snapshots and selection proceed, before and while a reload is
/// pending; another credential's write proceeds; and neither the reload nor another
/// write of the same credential overtakes the stalled one. The reload checks each
/// credential against the bytes its scan read, as Go c4c1d43e's stale-snapshot check does.
#[test]
fn a_stalled_credential_write_blocks_commands_but_not_reads() {
    let (dir, cfg, store) = stalled_store("stalled-write", &["a.json", "b.json"]);
    let before = store.get("a.json").unwrap().revision;
    let (entered, release) = stall_next_write(&dir.join("a.json"));
    let writer = spawn_bounded({
        let store = store.clone();
        move || {
            store
                .apply_patch("a.json", before, &token_patch("new"))
                .map(|c| c.revision)
        }
    });
    entered.recv_timeout(BOUND).expect("the write reached the disk");
    // Leases stay alive until the end: dropping one records a result and persists.
    let mut leases = Vec::new();
    assert_reads_proceed(&store, &mut leases, "during the write");
    let other = spawn_bounded({
        let store = store.clone();
        move || {
            let revision = store.get("b.json").unwrap().revision;
            store.apply_patch("b.json", revision, &token_patch("b2")).map(|_| ())
        }
    });
    assert!(
        other.recv_timeout(BLOCKED).is_err(),
        "durable commands serialize at the same service owner"
    );
    let rescan = rescan_with_the_pending_write(&store, &cfg, &dir);
    let reload = spawn_bounded({
        let store = store.clone();
        move || store.reconcile_scanned(rescan.credentials, &rescan.read)
    });
    assert!(
        reload.recv_timeout(BLOCKED).is_err(),
        "the reload overtook the stalled write"
    );
    assert_reads_proceed(&store, &mut leases, "while a reload is pending");
    let same = spawn_bounded({
        let store = store.clone();
        move || store.apply_patch("a.json", before, &token_patch("other")).map(|_| ())
    });
    assert!(
        same.recv_timeout(BLOCKED).is_err(),
        "a write of the same credential overtook it"
    );
    release.send(()).unwrap();
    let published = writer
        .recv_timeout(BOUND)
        .expect("the write finished")
        .expect("and published");
    assert!(published > before);
    assert!(matches!(other.recv_timeout(BOUND), Ok(Ok(()))));
    reload.recv_timeout(BOUND).expect("the reload finished");
    assert!(
        matches!(same.recv_timeout(BOUND), Ok(Err(PatchError::Stale { .. }))),
        "the same-credential write saw the published revision"
    );
    drop(leases);
    let file: Map<String, Value> = serde_json::from_slice(&std::fs::read(dir.join("a.json")).unwrap()).unwrap();
    assert_eq!(file["access_token"], "new");
    let a = store.get("a.json").unwrap();
    assert_eq!(
        a.metadata.get("reloaded"),
        Some(&Value::Bool(true)),
        "the reload landed last"
    );
    assert!(a.revision > published);
    assert_eq!(store.get("b.json").unwrap().metadata["access_token"], "b2");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// An edit that renames credential A to B's ID replaces B, so it must not run while
/// a write of B is between its revision check and its publication.
#[test]
fn an_identity_change_waits_for_a_write_of_the_credential_it_replaces() {
    let (dir, _cfg, store) = stalled_store("identity-change", &["a.json", "b.json"]);
    let b = store.get("b.json").unwrap().revision;
    let a = store.get("a.json").unwrap();
    let (entered, release) = stall_next_write(&dir.join("b.json"));
    let writer = spawn_bounded({
        let store = store.clone();
        move || store.apply_patch("b.json", b, &token_patch("b2")).map(|c| c.revision)
    });
    entered.recv_timeout(BOUND).expect("B's write reached the disk");
    let mut renamed = Credential::clone(&a);
    renamed.id = "b.json".into();
    renamed.metadata.insert("access_token".into(), "renamed".into());
    let replace = spawn_bounded({
        let store = store.clone();
        move || {
            let bytes = br#"{"type":"claude","access_token":"renamed"}"#;
            store.replace_file_backed("a.json", a.revision, bytes, Some(renamed))
        }
    });
    assert!(replace.recv_timeout(BLOCKED).is_err(), "the rename overtook B's write");
    release.send(()).unwrap();
    let written = writer.recv_timeout(BOUND).expect("B's write finished");
    assert!(written.is_ok(), "B's write was published, not dropped: {written:?}");
    assert!(matches!(replace.recv_timeout(BOUND), Ok(Ok(()))));
    let ids: Vec<String> = store.snapshot().iter().map(|c| c.id.clone()).collect();
    assert_eq!(ids, ["b.json"]);
    assert_eq!(store.get("b.json").unwrap().metadata["access_token"], "renamed");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A scanned SQLite document cannot overwrite a later durable save or deletion.
#[test]
fn a_stale_scan_cannot_undo_a_later_write() {
    let dir = std::env::temp_dir().join(format!("cooker-stale-scan-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("synthetic.json");
    std::fs::write(&path, br#"{"type":"codex","prefix":"pfx-8"}"#).unwrap();
    let mut cfg = Config::parse("").unwrap();
    cfg.auth_dir = dir.clone();
    let store = test_store(ck_provider::credentials::from_auth_dir(&cfg));
    let backend = store.credential_backend();
    let stale = backend.scan(&cfg).unwrap();
    let revision = store.get("synthetic.json").unwrap().revision;
    let mut patch = MetadataPatch::default();
    patch.set.insert("prefix".into(), "pfx-9".into());
    store.apply_patch("synthetic.json", revision, &patch).unwrap();
    let current = || store.get("synthetic.json").unwrap();
    let before = current();
    store.reconcile_scanned(stale.credentials, &stale.read);
    assert_eq!(current().metadata["prefix"], "pfx-9");
    assert_eq!(current().revision, before.revision);
    backend
        .save(&path, br#"{"type":"codex","prefix":"saved-edit"}"#)
        .unwrap();
    let saved = backend.scan(&cfg).unwrap();
    std::fs::write(&path, b"corrupt cache").unwrap();
    store.reconcile_scanned(saved.credentials, &saved.read);
    assert_eq!(
        current().metadata["prefix"],
        "saved-edit",
        "cache cannot veto a SQLite save"
    );
    let before = current();
    backend
        .save(&path, br#"{"type":"codex","prefix":"deleted-edit"}"#)
        .unwrap();
    let deleted = backend.scan(&cfg).unwrap();
    backend.delete(&path).unwrap();
    store.reconcile_scanned(deleted.credentials, &deleted.read);
    assert_eq!(
        current().revision,
        before.revision,
        "a deleted document's snapshot was applied"
    );
    std::fs::remove_dir_all(dir).unwrap();
}
