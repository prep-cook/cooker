// A lease here is `testing::select` (the flow's `Selector::pick` and, for its result,
// `CredentialStore::record_result` with `Selector::record`), and `fail(error)` classifies the
// failure as the flow does.
use super::*;

use std::sync::atomic::Ordering;

use ck_data_control::select::Outcome;
use ck_provider::credential::MetadataPatch;
use ck_provider::exec::ExecError;
use ck_quota::upstream::Record;
use serde_json::{Map, Value};

use std::{sync::mpsc, time::Duration};

use ck_provider::exec::FailureScope;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use crate::testing::Lease;

#[path = "credential_store_tests/cooldowns.rs"]
mod cooldowns;
#[path = "credential_store_tests/document_writes.rs"]
mod document_writes;
#[path = "par_refresh_hook_tests.rs"]
mod par_refresh_hook;
#[path = "credential_store_tests/revisions.rs"]
mod revisions;
#[path = "credential_store_tests/stalled_writes.rs"]
mod stalled_writes;
#[path = "credential_store_tests/suspension.rs"]
mod suspension;
use cooldowns::CountingBackend;
use stalled_writes::{BLOCKED, BOUND, stalled_store};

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

/// A test store without a `Runtime`: the store also takes the data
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
    CredentialStore::new(credentials, backend, control(), Rules::new(&cfg.routing, &cfg))
}

/// A file credential of `provider` in a private directory.
fn cred(id: &str, provider: &str, disabled: bool) -> Credential {
    let mut metadata = Map::new();
    metadata.insert("type".into(), provider.into());
    metadata.insert("disabled".into(), disabled.into());
    thread_local! {
        static DIR: std::path::PathBuf = std::env::temp_dir().join(format!("cooker-runtime-credentials-{}", uuid::Uuid::new_v4()));
    }
    DIR.with(|dir| {
        std::fs::create_dir_all(dir).unwrap();
        ck_provider::credentials::from_document(dir, &dir.join(id), metadata)
            .unwrap()
            .unwrap()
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

// The store halves the tests above do not reach, each pinning one
// behaviour of `record_result`, `reconcile` and `clear_disabled_cooldowns` over the
// `Selector`.

/// `finish_shutdown`: a credential normalization already writing when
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

/// An observation names the store generation and the selected credential. A change to the store
/// at the same moment delays both; they do not go missing.
#[test]
fn an_observed_credential_waits_for_a_store_change() {
    let store = test_store(vec![cred("a.json", "kimi", false)]);
    let (epoch, selected) = {
        let inner = store.read();
        (inner.epoch, inner.creds[0].clone())
    };
    let changing = store.inner.write().unwrap();
    let ready = std::sync::Barrier::new(3);
    let observed = std::thread::scope(|scope| {
        let slot = scope.spawn(|| {
            ready.wait();
            store.observed_slot(epoch, &selected)
        });
        let current = scope.spawn(|| {
            ready.wait();
            store.observed_epoch(epoch)
        });
        ready.wait();
        std::thread::sleep(Duration::from_millis(50));
        drop(changing);
        (slot.join().unwrap(), current.join().unwrap())
    });
    assert_eq!(observed, (Some(1), true));
}
