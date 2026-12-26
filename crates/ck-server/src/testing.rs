// The runtime is built from configuration text over data control, a quota store that never
// saves and a stream store in the test directory.
//! Test fixtures shared by the unit tests.

pub(crate) mod installation_effects;
// The cooker slice tests' mock upstream; both files read `super::WAIT`.
#[allow(dead_code)]
#[path = "../../cooker/tests/slice_chat/http.rs"]
pub(crate) mod http;
#[allow(dead_code)]
#[path = "../../cooker/tests/slice_chat/mock.rs"]
pub(crate) mod mock;
const WAIT: std::time::Duration = std::time::Duration::from_secs(15);

/// One-shot synchronization between a selected lease and its provider dispatch.
pub(crate) struct DispatchGate {
    pub ready: tokio::sync::oneshot::Sender<()>,
    pub release: tokio::sync::oneshot::Receiver<()>,
}

/// Per-runtime scheduler time, including the wall-clock conversion used by SQLite.
/// HTTP and storage tasks keep running while cooldown time changes only explicitly.
pub struct SchedulerClock {
    elapsed: ck_stream::ManualClock,
    monotonic: std::time::Instant,
    wall: std::time::SystemTime,
}

impl Default for SchedulerClock {
    fn default() -> Self {
        Self {
            elapsed: Default::default(),
            monotonic: std::time::Instant::now(),
            wall: std::time::SystemTime::now(),
        }
    }
}

impl SchedulerClock {
    #[expect(
        dead_code,
        reason = "used by the quota_trust integration test, which moves with the provider executors (migration-map §8 V18)"
    )]
    pub fn advance(&self, duration: std::time::Duration) {
        self.elapsed.advance(duration);
    }

    pub(crate) fn now(&self) -> std::time::Instant {
        self.monotonic + ck_stream::Clock::now(&self.elapsed)
    }

    pub fn wall(&self) -> std::time::SystemTime {
        self.wall + ck_stream::Clock::now(&self.elapsed)
    }
}

use std::sync::Arc;

use ck_config::Config;
use ck_data_control::{DataControl, RequestIds};
use ck_quota::{Image, Store, TokioClock};

use crate::Runtime;

/// The saved counts, in memory.
#[derive(Default)]
pub(crate) struct Counts {
    saved: std::sync::Mutex<Image>,
    /// Whether every save fails.
    pub(crate) failing: std::sync::atomic::AtomicBool,
}

impl Counts {
    /// What the last save says the client key `id` used.
    pub(crate) fn used(&self, id: &str) -> u64 {
        self.saved.lock().unwrap().get(id).map_or(0, |record| record.used)
    }
}

impl Store for Counts {
    fn load(&self) -> std::io::Result<Image> {
        Ok(self.saved.lock().unwrap().clone())
    }

    fn save(&self, image: &Image) -> std::io::Result<()> {
        if self.failing.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(std::io::Error::other("the store fails"));
        }
        *self.saved.lock().unwrap() = image.clone();
        Ok(())
    }
}

/// Nothing to load, and a save fails.
struct NoQuota;

impl Store for NoQuota {
    fn load(&self) -> std::io::Result<Image> {
        Ok(Image::new())
    }

    fn save(&self, _: &Image) -> std::io::Result<()> {
        Err(std::io::Error::other("no quota store"))
    }
}

/// A runtime serving the configuration `text`, over a fresh credential database in its own
/// directory under the temporary directory.
pub(crate) async fn runtime(text: &str) -> Arc<Runtime> {
    let streams = ck_stream::Store::open(ck_stream::Config::from_environment().unwrap()).unwrap();
    runtime_with_streams(text, streams).await
}

pub(crate) async fn runtime_with_streams(text: &str, streams: ck_stream::Store) -> Arc<Runtime> {
    let dir = std::env::temp_dir().join(format!("ck-runtime-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let store = Arc::new(config_store(&dir.join("cooker.db")).unwrap());
    let db = crate::store::credential_store::CredentialDb::initialize(store).unwrap();
    let mut config = Config::parse(text).unwrap();
    config.auth_dir = db.auth_dir();
    let config = Arc::new(config);
    let credentials = ck_provider::credentials::from_config(&config);
    let control = control(config).await;
    Runtime::new(control, streams, credentials, db).unwrap()
}

/// Data control over `config` with no quota store (nothing restored, every save fails).
pub(crate) async fn control(config: Arc<Config>) -> Arc<DataControl> {
    let (quota, _writer) = ck_quota::start(Arc::new(NoQuota), Arc::new(TokioClock)).await.unwrap();
    Arc::new(DataControl::new(config, quota, RequestIds::new(16)))
}

/// [`control`] for synchronous code: built on a thread of its own, so synchronous and Tokio
/// tests can both call it. The quota writer's runtime ends with that thread; no test using
/// this settles quota.
pub(crate) fn control_blocking(config: Config) -> Arc<DataControl> {
    std::thread::spawn(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(control(Arc::new(config)))
    })
    .join()
    .unwrap()
}

/// Old `Runtime::new(config, credentials, executors, db)` for tests: data control over
/// `config` and a stream store (executors are not part of this runtime).
pub(crate) fn runtime_new(
    config: Config,
    credentials: Vec<ck_provider::credential::Credential>,
    db: Arc<crate::store::credential_store::CredentialDb>,
) -> Arc<Runtime> {
    let streams = ck_stream::Store::open(ck_stream::Config::from_environment().unwrap()).unwrap();
    Runtime::new(control_blocking(config), streams, credentials, db).unwrap()
}

/// A runtime over a test's existing
/// private credential database that has noted the documents it was loaded from.
pub(crate) fn runtime_with_db(
    config: Config,
    credentials: Vec<ck_provider::credential::Credential>,
    db: Arc<crate::store::credential_store::CredentialDb>,
) -> Arc<Runtime> {
    use sha2::Digest;
    let read = db
        .documents()
        .expect("test source documents")
        .into_iter()
        .map(|(path, bytes)| (path, sha2::Sha256::digest(bytes).into()))
        .collect();
    let rt = runtime_new(config, credentials, db);
    rt.store().note_loaded(&read);
    rt
}

pub(crate) fn management_runtime(
    mut config: Config,
    mut credentials: Vec<ck_provider::credential::Credential>,
    executors: ck_provider::executors::Executors,
) -> Arc<Runtime> {
    let dir = std::path::Path::new("/var/tmp").join(format!("cooker-runtime-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).expect("private runtime directory");
    let store = Arc::new(config_store(&dir.join("test.db")).expect("test database"));
    let original = config.auth_dir.clone();
    let db = crate::store::credential_store::CredentialDb::initialize(store).expect("test credentials");
    seed_credentials(&db, &original);
    for credential in &mut credentials {
        if let ck_provider::credential::Source::File(path) = &mut credential.source {
            let source = path.clone();
            if let Ok(relative) = source.strip_prefix(&original) {
                *path = db.auth_dir().join(relative);
                for key in ["path", "source"] {
                    if credential
                        .attributes
                        .get(key)
                        .is_some_and(|value| value == source.to_string_lossy().as_ref())
                    {
                        credential.attributes.insert(key.into(), path.display().to_string());
                    }
                }
            }
            if db.read(path).expect("test credential read").is_none()
                && let Ok(bytes) = std::fs::read(&source)
            {
                db.save(path, &bytes).expect("test credential seed");
            }
        }
    }
    config.auth_dir = db.auth_dir();
    management_runtime_with_db(config, credentials, executors, db)
}

pub(crate) fn management_runtime_with_db(
    config: Config,
    credentials: Vec<ck_provider::credential::Credential>,
    executors: ck_provider::executors::Executors,
    db: Arc<crate::store::credential_store::CredentialDb>,
) -> Arc<Runtime> {
    let mut rt = runtime_with_db(config, credentials, db);
    Arc::get_mut(&mut rt).unwrap().executors = executors;
    rt
}
/// Old `CredentialStore::select(Selection { provider, model, exclude })`: the flow's pick
/// (`Selector::pick` over the store's snapshot, flow.rs `attempts`) at the store's clock.
pub(crate) fn select(
    control: &Arc<DataControl>,
    store: &Arc<crate::runtime::credential_store::CredentialStore>,
    provider: &str,
    model: &str,
    exclude: &[&str],
) -> Option<Lease> {
    use ck_data_control::select::{Candidate, RouteMatch, Selection, SessionKeys};
    use ck_provider::candidate::ProviderCandidate;
    let rules = store.rules();
    let candidates: Vec<Arc<ProviderCandidate>> = store
        .snapshot()
        .into_iter()
        .filter(|c| c.provider == provider)
        .map(|c| {
            Arc::new(ProviderCandidate::new(
                c,
                &rules,
                model,
                model.into(),
                Default::default(),
            ))
        })
        .collect();
    let refs: Vec<&dyn Candidate> = candidates.iter().map(|c| &**c as &dyn Candidate).collect();
    let route = RouteMatch {
        model: model.into(),
        providers: vec![provider.into()],
        load_balancer: None,
        retry_round: 0,
    };
    let exclude: Vec<String> = exclude.iter().map(|e| (*e).to_owned()).collect();
    let session = SessionKeys::default();
    let config = control.config();
    let selection = Selection {
        routing: config.routing(),
        route: &route,
        session: &session,
        lcp: None,
        exclude: &exclude,
    };
    let picked = control.selector().pick(selection, &refs, store_now(store)).ok()?;
    Some(Lease {
        control: control.clone(),
        store: store.clone(),
        candidate: candidates[picked.index].clone(),
        picked,
        config,
        route,
        reported: false,
    })
}

fn store_now(store: &crate::runtime::credential_store::CredentialStore) -> std::time::Instant {
    store
        .clock
        .get()
        .map_or_else(std::time::Instant::now, |clock| clock.now())
}

/// Old store-bound `Lease`: one pick's result goes through
/// [`CredentialStore::record_result`](crate::runtime::credential_store::CredentialStore::record_result)
/// and the `Selector`, as flow.rs `Lease::note` does; a lease dropped unreported reports
/// `Cancelled`.
pub(crate) struct Lease {
    control: Arc<DataControl>,
    store: Arc<crate::runtime::credential_store::CredentialStore>,
    candidate: Arc<ck_provider::candidate::ProviderCandidate>,
    picked: ck_data_control::select::Picked,
    /// The configuration the pick was made under; its result is recorded under it too.
    config: Arc<ck_config::Config>,
    route: ck_data_control::select::RouteMatch,
    reported: bool,
}

impl Lease {
    pub(crate) fn credential(&self) -> &Arc<ck_provider::credential::Credential> {
        &self.candidate.credential
    }

    pub(crate) fn complete(mut self, outcome: ck_data_control::select::Outcome) {
        self.report(outcome);
    }

    /// Old `complete(Outcome::Failure(error))`: the failure classified as the flow does.
    pub(crate) fn fail(self, error: ck_provider::exec::ExecError) {
        let failure = ck_provider::candidate::classify(&error, &self.candidate.credential, &self.store.rules());
        self.complete(ck_data_control::select::Outcome::Failure(failure));
    }

    fn report(&mut self, outcome: ck_data_control::select::Outcome) {
        if std::mem::replace(&mut self.reported, true) {
            return;
        }
        let now = store_now(&self.store);
        let session = ck_data_control::select::SessionKeys::default();
        let selection = ck_data_control::select::Selection {
            routing: self.config.routing(),
            route: &self.route,
            session: &session,
            lcp: None,
            exclude: &[],
        };
        self.store.record_result(&self.candidate.credential, &outcome, || {
            self.control
                .selector()
                .record(selection, &self.picked, &*self.candidate, &outcome, now);
        });
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.report(ck_data_control::select::Outcome::Cancelled);
    }
}

/// Opens a fixture database with a private working/coordinator namespace beside
/// its snapshot. This must be used even by integration tests, where cfg(test)
/// does not apply to this library. Never changes process-global TMPDIR.
pub fn config_store(path: &std::path::Path) -> anyhow::Result<crate::store::config_store::ConfigStore> {
    config_store_mode(path, true)
}

/// The same fixture namespace, opening only an existing database (offline reads).
pub fn existing_config_store(path: &std::path::Path) -> anyhow::Result<crate::store::config_store::ConfigStore> {
    config_store_mode(path, false)
}

fn config_store_mode(path: &std::path::Path, create: bool) -> anyhow::Result<crate::store::config_store::ConfigStore> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."));
    if create {
        std::fs::create_dir_all(parent)?;
    }
    let root = std::fs::canonicalize(parent)?.join(".cooker-test-storage");
    crate::store::config_store::ConfigStore::open_in(path, create, root)
}

/// Executes fixture SQL on a fresh copy of canonical state, then installs the
/// resulting fixture state. Do not retain raw SQLite handles across runtime calls.
pub fn database_execute(store: &crate::store::config_store::ConfigStore, sql: &str) -> anyhow::Result<()> {
    store.fixture_execute(sql)
}

/// Opens a test-only SQL connection to the mutable database for failure injection.
/// Keep `store` alive until this connection is closed; `store.path()` names the
/// immutable published backup, not the database the runtime writes.
pub fn database_connection(store: &crate::store::config_store::ConfigStore) -> rusqlite::Connection {
    let path = store.conn().unwrap().path().expect("on-disk test database").to_owned();
    rusqlite::Connection::open(path).expect("test database connection")
}

pub(crate) struct BlockedPublication {
    path: std::path::PathBuf,
    permissions: std::fs::Permissions,
}

impl Drop for BlockedPublication {
    fn drop(&mut self) {
        std::fs::set_permissions(&self.path, self.permissions.clone()).expect("restore publication permissions");
    }
}

/// Under paused time, ends the responses in progress as the shutdown limit does, then polls
/// `shutdown` past the wait for the work that did not finish, into its wait for the started
/// sign-in saves.
pub(crate) async fn poll_past_the_shutdown_limit(rt: &Runtime, mut shutdown: std::pin::Pin<&mut impl Future>) {
    use futures_util::FutureExt as _;
    rt.response_cut.cancel();
    assert!(shutdown.as_mut().now_or_never().is_none(), "shutdown did not wait");
    tokio::time::advance(crate::net::listener::CLOSE_WITHIN + std::time::Duration::from_millis(1)).await;
    assert!(shutdown.as_mut().now_or_never().is_none(), "shutdown did not wait");
}

/// Keep the snapshot readable but make its atomic replacement fail, after a writer
/// has installed its recovery checkpoint.
pub(crate) fn block_publication(path: &std::path::Path) -> BlockedPublication {
    #[cfg(unix)]
    let path = path.parent().expect("snapshot parent");
    let permissions = std::fs::metadata(path).unwrap().permissions();
    let mut blocked = permissions.clone();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        blocked.set_mode(0o500);
    }
    #[cfg(not(unix))]
    blocked.set_readonly(true);
    std::fs::set_permissions(path, blocked).unwrap();
    BlockedPublication {
        path: path.to_owned(),
        permissions,
    }
}

pub(crate) mod publication_effects {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};

    fn counters() -> &'static Mutex<HashMap<PathBuf, Arc<AtomicUsize>>> {
        static COUNTERS: OnceLock<Mutex<HashMap<PathBuf, Arc<AtomicUsize>>>> = OnceLock::new();
        COUNTERS.get_or_init(Mutex::default)
    }

    /// Counts completed published-file installs for one private fixture. No
    /// callbacks run at the storage edge, and setup effects are excluded by scope.
    pub(crate) struct Counter {
        path: PathBuf,
        count: Arc<AtomicUsize>,
    }

    impl Counter {
        pub(crate) fn new(store: &crate::store::config_store::ConfigStore) -> Self {
            let path = store.path().expect("published fixture").to_owned();
            let count = Arc::new(AtomicUsize::new(0));
            assert!(counters().lock().unwrap().insert(path.clone(), count.clone()).is_none());
            Self { path, count }
        }

        pub(crate) fn get(&self) -> usize {
            self.count.load(Ordering::SeqCst)
        }
    }

    impl Drop for Counter {
        fn drop(&mut self) {
            counters().lock().unwrap().remove(&self.path);
        }
    }

    pub(crate) fn installed(path: &Path) {
        if let Some(count) = counters().lock().unwrap().get(path) {
            count.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn counter_is_target_scoped_and_counts_equal_byte_publications() {
        let root = std::env::temp_dir().join(format!("cooker-publication-counter-{}", uuid::Uuid::new_v4()));
        let stores = ["one.db", "two.db"].map(|name| Arc::new(super::config_store(&root.join(name)).unwrap()));
        let backends = stores
            .each_ref()
            .map(|store| crate::store::credential_store::CredentialDb::initialize(store.clone()).unwrap());
        let path = backends[0].auth_dir().join("a.json");
        let bytes = br#"{"type":"claude","access_token":"private-test"}"#;
        backends[0].save(&path, bytes).unwrap();
        let counter = Counter::new(&stores[0]);
        backends[1].save(&backends[1].auth_dir().join("b.json"), bytes).unwrap();
        assert_eq!(counter.get(), 0, "other private targets cannot affect this fixture");
        for _ in 0..2 {
            backends[0].save(&path, bytes).unwrap();
        }
        assert_eq!(counter.get(), 2, "identical bytes still incur two durable installs");
        drop(counter);
        let counter = Counter::new(&stores[0]);
        assert_eq!(counter.get(), 0, "new scope must not inherit an old count");
        backends[0].save(&path, bytes).unwrap();
        assert_eq!(counter.get(), 1);
        drop(counter);
        drop(backends);
        drop(stores);
        std::fs::remove_dir_all(root).unwrap();
    }
}

pub struct BlockedCheckpoint {
    path: std::path::PathBuf,
    parked: std::path::PathBuf,
}

impl Drop for BlockedCheckpoint {
    fn drop(&mut self) {
        std::fs::remove_dir(&self.path).expect("remove checkpoint obstruction");
        std::fs::rename(&self.parked, &self.path).expect("restore old checkpoint");
    }
}

/// An explicit storage-effect fault: construction can complete, but installing
/// the checkpoint fails. The previous recovery artifact is retained unchanged.
pub fn block_checkpoint_install(store: &crate::store::config_store::ConfigStore) -> BlockedCheckpoint {
    let path = std::path::PathBuf::from(database_connection(store).path().unwrap());
    let parked = path.with_extension("blocked-checkpoint");
    std::fs::rename(&path, &parked).unwrap();
    std::fs::create_dir(&path).unwrap();
    BlockedCheckpoint { path, parked }
}

/// Saves every `.json` file under `dir` to `db` at the same relative name: the
/// credentials a fixture staged on disk. The database is the only credential source, so
/// a fixture saves its credentials after `initialize`, never before it.
pub fn seed_credentials(db: &crate::store::credential_store::CredentialDb, dir: &std::path::Path) {
    // The staged files are listed before the first save, and the database's own working
    // directory is skipped: a fixture may stage them beside `config.db`, and a save
    // materializes its working copy there, which a live walk would seed a second time.
    fn walk(skip: &std::path::Path, dir: &std::path::Path, found: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries {
            let path = entry.expect("test auth-dir entry").path();
            if std::fs::canonicalize(&path).is_ok_and(|real| real == skip) {
                continue;
            }
            if path.is_dir() {
                walk(skip, &path, found);
            } else if path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("json")) {
                found.push(path);
            }
        }
    }
    if dir.as_os_str().is_empty() {
        return;
    }
    let skip = std::fs::canonicalize(db.auth_dir()).unwrap_or_else(|_| db.auth_dir());
    let mut found = Vec::new();
    walk(&skip, dir, &mut found);
    for path in found {
        let bytes = std::fs::read(&path).expect("test credential file");
        db.save(&db.auth_dir().join(path.strip_prefix(dir).unwrap()), &bytes)
            .expect("test credential seed");
    }
}

pub fn without_auth_dir(yaml: &str) -> String {
    let lines: Vec<&str> = yaml.split_inclusive('\n').collect();
    let mut out: Vec<&str> = Vec::with_capacity(lines.len());
    for (i, line) in lines.iter().enumerate() {
        if line.trim_start().starts_with("auth-dir:") {
            continue;
        }
        if line.trim_end() == "oauth:" {
            let next = lines.iter().skip(i + 1).find(|l| !l.trim().is_empty());
            let nested = next.is_some_and(|n| n.starts_with(' ') && !n.trim_start().starts_with("auth-dir:"));
            if !nested {
                continue;
            }
        }
        out.push(line);
    }
    out.concat()
}
