// Source: prep-cook/cooker 546ca49d crates/ck-server/src/runtime/state.rs (the credential
// store's tests and test hooks of `mod tests`: :4598-5254 and :5582-6065). Changed: a lease is
// `testing::select` (the flow's `Selector::pick` and, for its result,
// `CredentialStore::record_result` with `Selector::record`) instead of `CredentialStore::select`,
// and `complete(Outcome::Failure(error))` is `fail(error)`, classified as the flow does; a
// runtime is `testing::runtime_new` (no executors); scheduler reads are ck-quota `Upstream`'s;
// cooldown records are ck-utils'; `shutdown_codex_refreshes` is `Runtime::finish_shutdown`.
use super::*;

use std::{sync::mpsc, time::Duration};

use ck_provider::exec::FailureScope;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use crate::testing::Lease;

fn control() -> Arc<DataControl> {
    crate::testing::control_blocking(Config::parse("").unwrap())
}

fn runtime_over(
    config: Config,
    credentials: Vec<Credential>,
    backend: Arc<crate::store::credential_store::CredentialDb>,
) -> Arc<crate::Runtime> {
    crate::testing::runtime_new(config, credentials, backend)
}

/// Old `Runtime`-less test store (state.rs `test_store`): the store now also takes the data
/// control it reconciles selection through and the provider rules.
fn test_store(credentials: Vec<Credential>) -> Arc<CredentialStore> {
    let backend = private_backend(&credentials);
    store_over(credentials, backend)
}

/// Old `CredentialStore::new(credentials, backend)` for an empty configuration.
fn store_over(
    credentials: Vec<Credential>,
    backend: Arc<crate::store::credential_store::CredentialDb>,
) -> Arc<CredentialStore> {
    let cfg = Config::parse("").unwrap();
    CredentialStore::new(credentials, backend, control(), Rules::new(cfg.routing(), &cfg))
}

/// Old `cred` (state.rs): a file credential of `provider` in a private directory.
fn cred(id: &str, provider: &str, disabled: bool) -> Credential {
    let mut metadata = Map::new();
    metadata.insert("type".into(), provider.into());
    metadata.insert("disabled".into(), disabled.into());
    thread_local! {
        static DIR: std::path::PathBuf = std::env::temp_dir().join(format!("cooker-runtime-credentials-{}", uuid::Uuid::new_v4()));
    }
    DIR.with(|dir| {
        std::fs::create_dir_all(dir).unwrap();
        Credential::from_file(dir, &dir.join(id), metadata).unwrap()
    })
}

fn select_model(store: &Arc<CredentialStore>, provider: &str, model: &str, exclude: &[&str]) -> Option<Lease> {
    crate::testing::select(&store.control, store, provider, model, exclude)
}

fn select(store: &Arc<CredentialStore>, provider: &str) -> Option<Lease> {
    select_model(store, provider, "", &[])
}

fn select_excluding(store: &Arc<CredentialStore>, provider: &str, exclude: &[&str]) -> Option<Lease> {
    select_model(store, provider, "", exclude)
}

type AdmitHook = (std::path::PathBuf, Box<dyn FnOnce() + Send>);

/// Runs once, for its file, after a refresh read the stored document it will adopt
/// and before it takes the credential writer to adopt it.
static BEFORE_RESTORE: Mutex<Vec<AdmitHook>> = Mutex::new(Vec::new());

pub(super) fn before_restore(path: &Path) {
    run_hook(&BEFORE_RESTORE, path);
}

fn run_hook(hooks: &Mutex<Vec<AdmitHook>>, path: &Path) {
    let hook = {
        let mut hooks = hooks.lock().unwrap();
        hooks.iter().position(|(p, _)| p == path).map(|i| hooks.remove(i).1)
    };
    if let Some(hook) = hook {
        hook();
    }
}

/// The next database save of `path` stops before committing its bytes,
/// before the file changes, until the returned release is sent or dropped.
pub(in crate::runtime) fn stall_next_write(path: &Path) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (entered_tx, entered) = std::sync::mpsc::channel();
    let (release, release_rx) = std::sync::mpsc::channel();
    STALLS
        .lock()
        .unwrap()
        .insert(path.to_path_buf(), (entered_tx, release_rx));
    (entered, release)
}

type Stall = (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);
static STALLS: std::sync::LazyLock<Mutex<HashMap<std::path::PathBuf, Stall>>> =
    std::sync::LazyLock::new(Mutex::default);

pub(super) fn stall_write(path: &Path) {
    let Some((entered, release)) = STALLS.lock().unwrap().remove(path) else {
        return;
    };
    let _ = entered.send(());
    let _ = release.recv();
}

fn sqlite_backend(
    dir: &Path,
) -> (
    Arc<crate::store::config_store::ConfigStore>,
    Arc<crate::store::credential_store::CredentialDb>,
) {
    let path = dir.to_string_lossy();
    let database = path
        .strip_suffix(".credentials")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| dir.join("config.db"));
    let store = Arc::new(crate::testing::config_store(&database).unwrap());
    let backend = crate::store::credential_store::CredentialDb::initialize(store.clone()).unwrap();
    crate::testing::seed_credentials(&backend, dir);
    (store, backend)
}

/// Seeds only explicit private fixtures.
fn private_backend(credentials: &[Credential]) -> Arc<crate::store::credential_store::CredentialDb> {
    let dir = std::env::temp_dir().join(format!("cooker-runtime-db-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_, backend) = sqlite_backend(&dir);
    for credential in credentials {
        if let Source::File(path) = &credential.source {
            assert!(
                path.starts_with(std::env::temp_dir()),
                "fixtures must use private source paths: {}",
                path.display()
            );
            let bytes = std::fs::read(path).unwrap_or_else(|_| serde_json::to_vec(&credential.metadata).unwrap());
            backend.save(path, &bytes).unwrap();
        }
    }
    backend
}

fn scan_private(
    backend: &crate::store::credential_store::CredentialDb,
    cfg: &Config,
) -> ck_provider::credentials::AuthScan {
    backend.scan(cfg).unwrap()
}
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

/// Runs `f` on its own thread; its result, or `None` while it is still running after
/// `wait`.
fn spawn_bounded<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> std::sync::mpsc::Receiver<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx
}

const BOUND: Duration = Duration::from_secs(5);
const BLOCKED: Duration = Duration::from_millis(300);

fn stalled_store(name: &str, files: &[&str]) -> (std::path::PathBuf, Config, Arc<CredentialStore>) {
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
    let read_and_select = |leases: &mut Vec<Lease>, when: &str| {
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
    };
    read_and_select(&mut leases, "during the write");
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
    // A scan made now still reads A's old file, which is c4c1d43e's stale snapshot;
    // this reload carries what the write is about to publish, so the end state shows
    // which one landed last. It also read B before B's queued write. Nothing orders
    // that write against the reload once both are released, so the reload checks B
    // against the bytes it read, as every production reload does, and B's write
    // survives either order.
    let backend = store.credential_backend();
    let mut rescan = backend.scan(&cfg).unwrap();
    rescan.read.remove(&dir.join("a.json")).expect("the scan read A");
    assert!(rescan.read.contains_key(&dir.join("b.json")), "the scan read B");
    let in_scan = rescan.credentials.iter_mut().find(|c| c.id == "a.json").unwrap();
    in_scan.metadata.insert("access_token".into(), "new".into());
    in_scan.metadata.insert("reloaded".into(), true.into());
    let reload = spawn_bounded({
        let store = store.clone();
        move || store.reconcile_scanned(rescan.credentials, &rescan.read)
    });
    assert!(
        reload.recv_timeout(BLOCKED).is_err(),
        "the reload overtook the stalled write"
    );
    read_and_select(&mut leases, "while a reload is pending");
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

#[test]
fn reconcile_keeps_unchanged_revisions_and_never_reuses_old_ones() {
    let store = test_store(vec![cred("a.json", "claude", false), cred("b.json", "claude", false)]);
    let a = store.get("a.json").unwrap();
    let b = store.get("b.json").unwrap();
    store.reconcile(vec![cred("a.json", "claude", false)]);
    assert!(
        Arc::ptr_eq(&store.get("a.json").unwrap(), &a),
        "unchanged credential kept as is"
    );
    assert!(store.get("b.json").is_none());
    store.reconcile(vec![cred("a.json", "claude", false), cred("b.json", "claude", false)]);
    assert!(
        store.get("b.json").unwrap().revision > b.revision,
        "re-created credential gets a new revision"
    );
}

#[test]
fn attribute_only_reload_changes_priority_and_rejects_stale_outcome() {
    let a = cred("a.json", "claude", false);
    let mut b = cred("b.json", "claude", false);
    b.attributes.insert("priority".into(), "1".into());
    let store = test_store(vec![a.clone(), b.clone()]);
    let old = select(&store, "claude").unwrap();
    assert_eq!(old.credential().id, "b.json");
    let revision = old.credential().revision;
    b.attributes.insert("priority".into(), "2".into());
    store.reconcile(vec![a, b]);
    assert!(store.get("b.json").unwrap().revision > revision);
    old.fail(ExecError::local(401, FailureScope::Credential, "expired"));
    let current = select(&store, "claude").unwrap();
    assert_eq!(
        current.credential().id,
        "b.json",
        "stale outcome must not cool new revision"
    );
    assert_eq!(current.credential().attributes["priority"], "2");
    current.complete(Outcome::Success);
    assert_eq!(store.stats().failure, 1);
    assert_eq!(store.stats().success, 1);
}

#[test]
fn stale_lease_cannot_poison_deleted_and_recreated_credential() {
    let credential = cred("a.json", "claude", false);
    let store = test_store(vec![credential.clone()]);
    let old = select(&store, "claude").unwrap();
    store.reconcile(Vec::new());
    store.reconcile(vec![credential]);
    old.fail(ExecError::local(429, FailureScope::Credential, "quota"));
    select(&store, "claude").unwrap().complete(Outcome::Success);
    assert_eq!(store.stats().failure, 1);
    assert_eq!(store.stats().success, 1);
}

/// Go `Manager.persist` after `MarkResult`: the auth file gains `"disabled": false`
/// in `json.Marshal` form (sorted keys, float64 numbers, HTML escaping, no newline)
/// once, and is not rewritten while it already holds that JSON.
#[test]
fn first_use_persists_disabled_in_go_marshal_form() {
    let dir = std::env::temp_dir().join(format!(
        "persist-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("a.json");
    let original = "{\"type\":\"claude\",\"email\":\"a<b>@x.invalid\",\"n\":1.50,\"big\":1e3,\"nested\":{\"z\":1,\"a\":[true,null]}}\n";
    std::fs::write(&path, original).unwrap();
    let metadata: Map<String, Value> = serde_json::from_str(original).unwrap();
    let store = test_store(vec![Credential::from_file(&dir, &path, metadata).unwrap()]);
    let revision = store.get("a.json").unwrap().revision;
    select_model(&store, "claude", "m", &[])
        .unwrap()
        .complete(Outcome::Success);
    let written = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        written,
        r#"{"big":1000,"disabled":false,"email":"a\u003cb\u003e@x.invalid","n":1.5,"nested":{"a":[true,null],"z":1},"type":"claude"}"#
    );
    let current = store.get("a.json").unwrap();
    assert_eq!(current.revision, revision, "a neutral write keeps the revision");
    assert_eq!(current.metadata.get("disabled"), Some(&Value::Bool(false)));
    assert_eq!(current.metadata.get("big"), Some(&Value::from(1000)));
    // The watcher's reload of the written file changes nothing.
    let reloaded: Map<String, Value> = serde_json::from_str(&written).unwrap();
    store.reconcile(vec![Credential::from_file(&dir, &path, reloaded).unwrap()]);
    assert_eq!(store.get("a.json").unwrap().revision, revision);
    // Same JSON in another layout is left alone.
    store
        .credential_backend()
        .save(&path, b"{\"type\":\"claude\", \"disabled\":false}")
        .unwrap();
    let mut metadata = Map::new();
    metadata.insert("type".into(), "claude".into());
    metadata.insert("disabled".into(), false.into());
    store.reconcile(vec![Credential::from_file(&dir, &path, metadata).unwrap()]);
    select_model(&store, "claude", "m", &[])
        .unwrap()
        .complete(Outcome::Success);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "{\"type\":\"claude\", \"disabled\":false}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A result recorded after a refresh committed a newer revision must not write the
/// older token back (Go persists under the manager lock with generation checks).
#[test]
fn stale_result_does_not_overwrite_a_refreshed_credential() {
    let dir = std::env::temp_dir().join(format!(
        "stale-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("a.json");
    std::fs::write(&path, r#"{"type":"claude","access_token":"old"}"#).unwrap();
    let metadata: Map<String, Value> = serde_json::from_str(r#"{"type":"claude","access_token":"old"}"#).unwrap();
    let store = test_store(vec![Credential::from_file(&dir, &path, metadata).unwrap()]);
    let stale = store.get("a.json").unwrap();
    let mut patch = MetadataPatch::default();
    patch.set.insert("access_token".into(), "new".into());
    store.apply_patch("a.json", stale.revision, &patch).unwrap();
    let refreshed = std::fs::read_to_string(&path).unwrap();
    store.persist_credential(&stale).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), refreshed);
    assert!(refreshed.contains("\"new\"") && refreshed.contains("\"disabled\":false"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// SQLite cooldown snapshots survive restart and reset, and restore Go-format records.
#[test]
fn cooldowns_persist_restore_and_reset_through_sqlite() {
    let dir = std::env::temp_dir().join(format!(
        "cds-rt-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let config = || {
        let mut config = Config::parse("routing:\n  cooldown:\n    save-cooldown-status: true\n").unwrap();
        config.auth_dir = dir.clone();
        config
    };
    let creds = || {
        let metadata = |p: &str| {
            let mut m = Map::new();
            m.insert("type".into(), p.into());
            m
        };
        vec![
            Credential::from_file(&dir, &dir.join("a.json"), metadata("claude")).unwrap(),
            Credential::from_file(&dir, &dir.join("b.json"), metadata("claude")).unwrap(),
        ]
    };
    let backend = private_backend(&creds());
    let rt = runtime_over(config(), creds(), backend.clone());
    let lease = select_model(&rt.store, "claude", "m1", &["b.json"]).unwrap();
    let mut quota = ExecError::local(429, FailureScope::Model, "rate limited");
    quota.retry_after = Some(Duration::from_secs(120));
    lease.fail(quota);
    rt.store.flush_cooldowns();
    let saved = ck_utils::cooldown::Backend::load(&*backend).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!((&*saved[0].model, &*saved[0].reason), ("m1", "quota"));
    assert!(!dir.join("a.cds").exists(), "runtime writes only SQLite cooldowns");
    // A successful attempt on another credential changes no cooldown.
    select_model(&rt.store, "claude", "m1", &["a.json"])
        .unwrap()
        .complete(Outcome::Success);
    rt.store.flush_cooldowns();
    assert_eq!(ck_utils::cooldown::Backend::load(&*backend).unwrap().len(), 1);

    // A new process restores the cooldown.
    drop(rt);
    let rt = runtime_over(config(), creds(), backend.clone());
    let wait = rt
        .store
        .control
        .selector()
        .upstream()
        .wait("a.json", "m1", Instant::now())
        .unwrap();
    assert!(
        wait > Duration::from_secs(100) && wait <= Duration::from_secs(120),
        "{wait:?}"
    );
    assert_eq!(rt.store.reset_cooldown("a.json"), ["m1"]);
    rt.store.flush_cooldowns();
    assert!(ck_utils::cooldown::Backend::load(&*backend).unwrap().is_empty());

    // A file CLIProxyAPI wrote (local time with an offset) restores model and
    // credential-wide quota records; an expired record is dropped on rewrite.
    let at = |secs: i64| {
        (chrono::Utc::now() + chrono::Duration::seconds(secs))
            .with_timezone(&chrono::FixedOffset::east_opt(7200).unwrap())
            .to_rfc3339_opts(chrono::SecondsFormat::Nanos, false)
    };
    let go = format!(
        r#"{{"version":1,"auth_id":"b.json","provider":"claude","updated_at":"{now}","records":[
{{"provider":"claude","auth_id":"b.json","status":"cooling","next_retry_after":"{late}","reason":"credential_quota","quota":{{"exceeded":true,"reason":"credential_quota","next_recover_at":"{late}","observed_at":"0001-01-01T00:00:00Z"}},"last_error":{{"message":"credential quota","retryable":false,"http_status":429}},"updated_at":"{now}"}},
{{"provider":"claude","auth_id":"b.json","model":"m2","status":"cooling","next_retry_after":"{soon}","reason":"unauthorized","quota":{{"exceeded":false,"next_recover_at":"0001-01-01T00:00:00Z","observed_at":"0001-01-01T00:00:00Z"}},"last_error":{{"message":"unauthorized","retryable":false,"http_status":401}},"updated_at":"{now}"}},
{{"provider":"claude","auth_id":"b.json","model":"m4","status":"cooling","next_retry_after":"{soon}","reason":"quota","quota":{{"exceeded":true,"reason":"quota","next_recover_at":"{late}","observed_at":"0001-01-01T00:00:00Z"}},"updated_at":"{now}"}},
{{"provider":"claude","auth_id":"b.json","model":"m5","status":"cooling","next_retry_after":"{past}","reason":"quota","quota":{{"exceeded":true,"reason":"quota","next_recover_at":"{late}","observed_at":"0001-01-01T00:00:00Z"}},"updated_at":"{now}"}},
{{"provider":"claude","auth_id":"b.json","model":"m3","status":"cooling","next_retry_after":"{past}","reason":"boom","quota":{{"exceeded":false,"next_recover_at":"0001-01-01T00:00:00Z","observed_at":"0001-01-01T00:00:00Z"}},"updated_at":"{now}"}},
{{"provider":"claude","auth_id":"gone.json","model":"m1","status":"cooling","next_retry_after":"{late}","quota":{{"exceeded":false,"next_recover_at":"0001-01-01T00:00:00Z","observed_at":"0001-01-01T00:00:00Z"}},"updated_at":"{now}"}}]}}"#,
        now = at(0),
        late = at(600),
        soon = at(60),
        past = at(-5),
    );
    let mut go: serde_json::Value = serde_json::from_str(&go).unwrap();
    let records: Vec<ck_utils::cooldown::Record> = serde_json::from_value(go["records"].take()).unwrap();
    drop(rt);
    ck_utils::cooldown::Backend::save(&*backend, records, std::time::SystemTime::now()).unwrap();
    let rt = runtime_over(config(), creds(), backend.clone());
    let now = Instant::now();
    let upstream = rt.store.control.selector().upstream();
    let wait = |m: &str| upstream.wait("b.json", m, now).unwrap_or_default().as_secs();
    assert!((590..=600).contains(&wait("m9")), "credential quota blocks every model");
    assert!(upstream.quota_cooling("b.json", "m9", now));
    let records = upstream.records("b.json", "claude", now, std::time::SystemTime::now());
    let models: Vec<&str> = records.iter().map(|r| r.model.as_str()).collect();
    assert_eq!(
        models,
        ["", "m2", "m4"],
        "expired (by retry deadline) and unknown-credential records are dropped"
    );
    let m4 = records.iter().find(|r| r.model == "m4").unwrap();
    let left = m4
        .next_retry_after
        .unwrap()
        .duration_since(std::time::SystemTime::now())
        .unwrap();
    assert!(
        left > Duration::from_secs(590),
        "the later quota recovery wins: {left:?}"
    );
    rt.store.flush_cooldowns();
    let rewritten = ck_utils::cooldown::Backend::load(&*backend).unwrap();
    assert!(rewritten.iter().all(|r| r.auth_id != "gone.json" && r.model != "m3"));

    // Turning the option off persists the final state and stops writing.
    let mut disabled = Config::parse("").unwrap();
    disabled.auth_dir = dir.clone();
    rt.publish_config(disabled);
    rt.store.reset_cooldown("b.json");
    rt.store.flush_cooldowns();
    assert!(
        !ck_utils::cooldown::Backend::load(&*backend).unwrap().is_empty(),
        "no writes once disabled"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cooldown_sqlite_constructor_flushes_on_shutdown() {
    let dir = std::env::temp_dir().join(format!("cooker-cooldown-sqlite-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let (database, backend) = sqlite_backend(&dir);
    let auth = backend.auth_dir().join("a.json");
    backend
        .save(&auth, br#"{"type":"claude","access_token":"private-test"}"#)
        .unwrap();
    let mut config = Config::parse("routing: {cooldown: {save-cooldown-status: true}}\n").unwrap();
    config.auth_dir = backend.auth_dir();
    let scan = scan_private(&backend, &config);
    let rt = runtime_over(config, scan.credentials, backend.clone());
    rt.store.note_loaded(&scan.read);
    assert!(
        rt.store
            .control
            .selector()
            .upstream()
            .cooldowns_of("a.json", Instant::now())
            .is_empty()
    );
    rt.store.flush_cooldowns();
    assert!(ck_utils::cooldown::Backend::load(&*backend).unwrap().is_empty());
    let mut quota = ExecError::local(429, FailureScope::Model, "rate limited");
    quota.retry_after = Some(Duration::from_secs(120));
    select_model(&rt.store, "claude", "m2", &[]).unwrap().fail(quota);
    rt.clone().finish_shutdown().await.unwrap();
    let saved = ck_utils::cooldown::Backend::load(&*backend).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].model, "m2");
    drop(rt);
    drop(backend);
    drop(database);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_failed_final_cooldown_checkpoint_makes_shutdown_incomplete() {
    let dir = std::env::temp_dir().join(format!("cooker-cooldown-failure-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let (database, backend) = sqlite_backend(&dir);
    backend
        .save(
            &backend.auth_dir().join("a.json"),
            br#"{"type":"claude","access_token":"private-test"}"#,
        )
        .unwrap();
    let mut config = Config::parse("routing: {cooldown: {save-cooldown-status: true}}\n").unwrap();
    config.auth_dir = backend.auth_dir();
    let scan = scan_private(&backend, &config);
    let rt = runtime_over(config, scan.credentials, backend.clone());
    rt.store.note_loaded(&scan.read);
    rt.store.flush_cooldowns();
    let blocked = crate::testing::block_checkpoint_install(&database);
    let mut quota = ExecError::local(429, FailureScope::Model, "rate limited");
    quota.retry_after = Some(Duration::from_secs(120));
    select_model(&rt.store, "claude", "m2", &[]).unwrap().fail(quota);
    // Volatile scheduling feedback is immediate even though its checkpoint will fail.
    assert!(
        !rt.store
            .control
            .selector()
            .upstream()
            .cooldowns_of("a.json", Instant::now())
            .is_empty()
    );
    assert!(
        rt.clone().finish_shutdown().await.is_err(),
        "a lost final cooldown checkpoint must not report a complete shutdown"
    );
    drop(blocked);
    assert!(ck_utils::cooldown::Backend::load(&*backend).unwrap().is_empty());
    drop(rt);
    drop(backend);
    drop(database);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn cooldown_credential_normalization_leaves_async_worker_and_runs_once_per_revision() {
    let dir = std::env::temp_dir().join(format!("cooker-result-sqlite-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("a.json"),
        br#"{"type":"claude","access_token":"private-test"}"#,
    )
    .unwrap();
    let (database, backend) = sqlite_backend(&dir);
    let mut config = Config::parse("").unwrap();
    config.auth_dir = backend.auth_dir();
    let scan = scan_private(&backend, &config);
    let rt = runtime_over(config, scan.credentials, backend.clone());
    rt.store.note_loaded(&scan.read);
    let effects = crate::testing::publication_effects::Counter::new(&database);
    let (entered, ready) = tokio::sync::oneshot::channel();
    let (release, gate) = std::sync::mpsc::channel();
    let held = {
        let database = database.clone();
        std::thread::spawn(move || {
            let _conn = database.conn().unwrap();
            entered.send(()).unwrap();
            let _ = gate.recv_timeout(Duration::from_secs(5));
        })
    };
    ready.await.unwrap();
    let started = Instant::now();
    // Both outcome recording and another async job must finish while the real
    // storage coordination lock is held, not only after normalization drains.
    let completed = tokio::time::timeout(Duration::from_secs(1), async {
        tokio::join!(
            async {
                for _ in 0..2 {
                    select_model(&rt.store, "claude", "m1", &[])
                        .unwrap()
                        .complete(Outcome::Success);
                }
            },
            tokio::task::yield_now(),
        );
    })
    .await;
    let elapsed = started.elapsed();
    let _ = release.send(());
    held.join().unwrap();
    assert!(
        completed.is_ok() && elapsed < Duration::from_secs(1),
        "result recording stalled the async worker on storage: {elapsed:?}"
    );

    async fn drain(rt: &crate::Runtime) {
        rt.store.persistence_tasks.close();
        rt.store.persistence_tasks.wait().await;
        rt.store.persistence_tasks.reopen();
    }
    async fn outcomes(rt: &crate::Runtime) {
        for _ in 0..2 {
            select_model(&rt.store, "claude", "m1", &[])
                .unwrap()
                .complete(Outcome::Success);
        }
        drain(rt).await;
    }
    drain(&rt).await;
    assert_eq!(
        effects.get(),
        1,
        "one durable normalization, including the initial burst"
    );
    let normalized = backend.read(&backend.auth_dir().join("a.json")).unwrap().unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&normalized).unwrap()["disabled"], false);
    assert_eq!(std::fs::read(backend.auth_dir().join("a.json")).unwrap(), normalized);
    outcomes(&rt).await;
    assert_eq!(
        effects.get(),
        1,
        "same relevant revision must not repeat equal-byte I/O"
    );
    let revision = rt.store.get("a.json").unwrap().revision;
    drop(effects);

    // An unrelated configuration revision is a real save, outside the counted
    // window. It must not cause normalization of this credential again.
    database
        .commit_if(
            &[crate::store::config_store::Op::Put {
                kind: "setting".into(),
                id: "routing".into(),
                spec: serde_json::json!({"strategy":"fill-first"}),
                ord: None,
                description: None,
                if_rev: None,
                if_absent: false,
            }],
            "test",
            "unrelated",
            false,
            None,
        )
        .unwrap();
    let effects = crate::testing::publication_effects::Counter::new(&database);
    outcomes(&rt).await;
    assert_eq!(rt.store.get("a.json").unwrap().revision, revision);
    assert_eq!(effects.get(), 0, "unrelated revisions must not repeat normalization");
    assert_eq!(
        backend.read(&backend.auth_dir().join("a.json")).unwrap().unwrap(),
        normalized
    );
    drop(effects);

    let mut patch = MetadataPatch::default();
    patch.set.insert("note".into(), "new relevant source revision".into());
    rt.store.apply_patch("a.json", revision, &patch).unwrap();
    assert!(rt.store.get("a.json").unwrap().revision > revision);
    let effects = crate::testing::publication_effects::Counter::new(&database);
    outcomes(&rt).await;
    assert_eq!(
        effects.get(),
        1,
        "new relevant revision needs one normalization even for equal bytes"
    );
    outcomes(&rt).await;
    assert_eq!(
        effects.get(),
        1,
        "no redundant normalization after the new revision is saved"
    );
    rt.clone().finish_shutdown().await.unwrap();
    drop(effects);
    drop(rt);
    drop(backend);
    drop(database);
    std::fs::remove_dir_all(dir).unwrap();
}

// New (L2f): the store halves the moved tests above do not reach, each pinning one baseline
// behaviour of `record_result`, `reconcile` and `clear_disabled_cooldowns` over the
// `Selector`.

fn rate_limited(scope: FailureScope) -> ExecError {
    let mut error = ExecError::local(429, scope, "rate limited");
    error.retry_after = Some(Duration::from_secs(120));
    error
}

/// Old `record_model`: a Codex 401 that cools the credential schedules a background refresh
/// of the rejected revision; another provider's 401 does not (it refreshes inline).
#[test]
fn a_codex_401_marks_its_revision_for_a_background_refresh() {
    let store = test_store(vec![
        cred("codex.json", "codex", false),
        cred("claude.json", "claude", false),
    ]);
    let revision = store.get("codex.json").unwrap().revision;
    select(&store, "codex")
        .unwrap()
        .fail(ExecError::local(401, FailureScope::Credential, "unauthorized"));
    assert_eq!(
        store.unauthorized().pending.get("codex.json").map(|(r, _)| *r),
        Some(revision)
    );
    select(&store, "claude")
        .unwrap()
        .fail(ExecError::local(401, FailureScope::Credential, "unauthorized"));
    assert!(!store.unauthorized().pending.contains_key("claude.json"));
}

#[derive(Default)]
struct CountingBackend {
    saves: std::sync::atomic::AtomicUsize,
}

impl cooldown::Backend for CountingBackend {
    fn load(&self) -> Result<Vec<cooldown::Record>, String> {
        Ok(Vec::new())
    }

    fn save(&self, _: Vec<cooldown::Record>, _: std::time::SystemTime) -> Result<(), String> {
        self.saves.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// Go `MarkResult` persists cooldowns only when this credential's records changed.
#[test]
fn only_a_result_that_changes_cooldowns_persists_them() {
    let store = test_store(vec![cred("a.json", "claude", false), cred("b.json", "claude", false)]);
    let backend = Arc::new(CountingBackend::default());
    store.set_cooldown_backend(backend.clone());
    store.configure_cooldown_store(Some(std::env::temp_dir()));
    store.flush_cooldowns();
    let before = backend.saves.load(Ordering::SeqCst);
    select_model(&store, "claude", "m1", &["b.json"])
        .unwrap()
        .complete(Outcome::Success);
    store.flush_cooldowns();
    assert_eq!(
        backend.saves.load(Ordering::SeqCst),
        before,
        "nothing changed, nothing written"
    );
    select_model(&store, "claude", "m1", &["b.json"])
        .unwrap()
        .fail(rate_limited(FailureScope::Model));
    store.flush_cooldowns();
    assert_eq!(
        backend.saves.load(Ordering::SeqCst),
        before + 1,
        "the new cooldown is written"
    );
}

/// Old `scheduler.reconcile`: a credential removed from the set takes its upstream state
/// with it, so the same ID added again starts without the removed one's cooldown.
#[test]
fn a_removed_credential_forgets_its_cooldown() {
    let credential = cred("forget.json", "claude", false);
    let store = test_store(vec![credential.clone()]);
    select(&store, "claude")
        .unwrap()
        .fail(rate_limited(FailureScope::Credential));
    assert!(select(&store, "claude").is_none(), "the credential cools");
    store.reconcile(Vec::new());
    store.reconcile(vec![credential]);
    assert!(select(&store, "claude").is_some());
}

/// Go `clearDisabledCooldownStates`: a publication that turns cooling off for a credential
/// (here the global `routing.cooldown.disable-cooling`) clears the cooldowns it holds.
#[test]
fn publishing_disable_cooling_clears_existing_cooldowns() {
    let credentials = vec![cred("cool.json", "claude", false)];
    let rt = runtime_over(
        Config::parse("").unwrap(),
        credentials.clone(),
        private_backend(&credentials),
    );
    select(&rt.store, "claude")
        .unwrap()
        .fail(rate_limited(FailureScope::Credential));
    assert!(select(&rt.store, "claude").is_none(), "the credential cools");
    assert!(rt.publish_config(Config::parse("routing:\n  cooldown:\n    disable-cooling: true\n").unwrap()));
    assert!(select(&rt.store, "claude").is_some());
}

/// Old `finish_shutdown` (state.rs:676-700): a credential normalization already writing when
/// shutdown starts finishes before the store settles (its drain and the recovery admission,
/// which waits for the owner the write holds), so the final cooldown checkpoint is taken after
/// it and the shutdown reports only once the file holds the normalized document.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_settles_only_after_queued_normalization_drains() {
    let (dir, _cfg, store) = stalled_store("shutdown-order", &["a.json"]);
    store.set_cooldown_backend(Arc::new(CountingBackend::default()));
    let (entered, release) = stall_next_write(&dir.join("a.json"));
    select(&store, "claude").unwrap().complete(Outcome::Success);
    let entered = tokio::task::spawn_blocking(move || entered.recv_timeout(BOUND))
        .await
        .unwrap();
    entered.expect("the normalization reached the disk");
    let shutdown = tokio::spawn({
        let store = store.clone();
        async move { store.finish_shutdown().await }
    });
    tokio::time::sleep(BLOCKED).await;
    assert!(
        store.cooldown_write.lock().unwrap().is_some(),
        "the settlement started behind a queued normalization"
    );
    release.send(()).unwrap();
    tokio::time::timeout(BOUND, shutdown).await.unwrap().unwrap().unwrap();
    assert!(store.cooldown_write.lock().unwrap().is_none());
    let file: Map<String, Value> = serde_json::from_slice(&std::fs::read(dir.join("a.json")).unwrap()).unwrap();
    assert_eq!(file["disabled"], false);
    std::fs::remove_dir_all(&dir).unwrap();
}
