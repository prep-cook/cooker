//! The assembly layer: reads the config file, adapts ck-utils' [`JsonFile`]
//! to ck-quota's [`Store`], builds data control and the HTTP boundary (ck-server), and owns
//! the start and shutdown order: listener stop, in-flight finalizers ([`serve`]), then the
//! quota writer ([`Assembly::shutdown`]).

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use ck_config::Config;
use ck_data_control::{DataControl, RequestIds};
use ck_quota::{Snapshot, Store, TokioClock, Unsaved, Writer};
use ck_server::store::config_store::ConfigStore;
use ck_server::store::credential_store::CredentialDb;
use ck_utils::{AlreadyOwned, JsonFile};

pub mod discovery;

/// The quota image's file name inside `quota.directory`; its lock is `quota.json.lock`.
pub const QUOTA_FILE: &str = "quota.json";

/// Test seam of the e2e suite (crates/cooker/tests/slice_chat.rs): while the file this
/// variable names exists, the quota writer does not start a save; a running save finishes.
/// Debug builds only: a release binary has no such variable.
#[cfg(debug_assertions)]
pub const SAVE_GATE_ENV: &str = "COOKER_TEST_SAVE_GATE";

/// Test seam of crates/cooker/tests/shutdown_signal.rs: the milliseconds that replace
/// [`DRAIN_WITHIN`]. Debug builds only, like [`SAVE_GATE_ENV`].
#[cfg(debug_assertions)]
const DRAIN_LIMIT_ENV: &str = "COOKER_TEST_DRAIN_LIMIT_MS";

/// How long the responses in progress may go on after the shutdown signal.
const DRAIN_WITHIN: Duration = Duration::from_secs(30);

fn drain_limit() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(limit) = std::env::var(DRAIN_LIMIT_ENV).ok().and_then(|ms| ms.parse().ok()) {
        return Duration::from_millis(limit);
    }
    DRAIN_WITHIN
}

/// The config database: `--db`, else `CK_DB`, else `cooker.db` beside the config file.
pub fn db_path(flag: &str, config_file: &Path) -> PathBuf {
    if !flag.trim().is_empty() {
        return PathBuf::from(flag);
    }
    if let Some(env) = std::env::var_os("CK_DB").filter(|v| !v.is_empty()) {
        return PathBuf::from(env);
    }
    config_file
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .join("cooker.db")
}

/// What a first start imports when its YAML file is absent.
#[derive(Clone, Copy)]
pub enum FirstImport {
    /// An explicit `--config`: the file must exist.
    Required,
    /// The default `./config.yaml`: a fresh volume, or a blank file, starts with defaults and
    /// listens on `DEFAULT_PORT`. `Config::parse` itself still leaves an omitted port at 0.
    Defaults,
    /// `CK_DEPLOY=cloud`: an absent or blank file initializes an empty config, and the
    /// server waits for one.
    Cloud,
}

/// Opens the one config authority and imports YAML only before its first revision.
/// A required import that is missing fails before a new database file is created
/// A relative `quota.directory` resolves against the config file's directory.
pub fn load_config(db: &Path, config_file: &Path, first: FirstImport) -> anyhow::Result<(Arc<ConfigStore>, Config)> {
    let cloud = matches!(first, FirstImport::Cloud);
    let default_config = || format!("server:\n  port: {}\n", ck_config::DEFAULT_PORT);
    let read_import = || match std::fs::read_to_string(config_file) {
        Ok(text) if cloud && text.trim().is_empty() => Ok(String::new()),
        Ok(text) if matches!(first, FirstImport::Defaults) && text.trim().is_empty() => Ok(default_config()),
        Ok(text) => Ok(text),
        Err(e) if e.kind() == io::ErrorKind::NotFound => match first {
            FirstImport::Required => {
                Err(e).with_context(|| format!("read first config import {}", config_file.display()))
            }
            FirstImport::Defaults => Ok(default_config()),
            FirstImport::Cloud => Ok(String::new()),
        },
        Err(e) => Err(e).with_context(|| format!("read first config import {}", config_file.display())),
    };
    let mut text = if db.exists() { None } else { Some(read_import()?) };
    let store = Arc::new(ConfigStore::open(db)?);
    if store.is_empty()? {
        let text = match text.take() {
            Some(text) => text,
            None => read_import()?,
        };
        let done = store
            .import_yaml(&text, "import", &format!("import {}", config_file.display()))
            .with_context(|| format!("import config {} into {}", config_file.display(), db.display()))?;
        tracing::info!(
            revision = done.rev,
            "initialized config database {}; later starts do not read YAML",
            db.display()
        );
    }
    let loaded = store
        .load()
        .map_err(|e| anyhow::anyhow!("load config database {}: {e}", db.display()))?;
    Ok((store, beside(loaded.config, config_file)))
}

/// ck-config keeps `quota.directory` as written; a relative one is beside the config file.
fn beside(mut config: Config, config_file: &Path) -> Config {
    let dir = std::path::absolute(config_file)
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    if let Some(directory) = config.quota_directory.as_mut()
        && directory.is_relative()
    {
        *directory = dir.join(&*directory);
    }
    config
}

/// `<quota.directory>/quota.json` owned through `quota.json.lock` for this value's lifetime.
pub struct QuotaFile {
    file: JsonFile,
    #[cfg(debug_assertions)]
    gate: Option<PathBuf>,
}

impl QuotaFile {
    /// Takes the lock without waiting: another owner is an error that names the directory.
    pub fn open(directory: &Path) -> anyhow::Result<QuotaFile> {
        let file = JsonFile::open(directory, QUOTA_FILE).map_err(|error| {
            if error.get_ref().is_some_and(|inner| inner.is::<AlreadyOwned>()) {
                anyhow::anyhow!(
                    "quota directory {} is owned by another cooker process (is the service running?)",
                    directory.display()
                )
            } else {
                anyhow::Error::new(error).context(format!("open quota directory {}", directory.display()))
            }
        })?;
        Ok(QuotaFile {
            file,
            #[cfg(debug_assertions)]
            gate: None,
        })
    }

    /// Holds every save while `gate` exists ([`SAVE_GATE_ENV`]).
    #[cfg(debug_assertions)]
    pub fn with_save_gate(mut self, gate: Option<PathBuf>) -> QuotaFile {
        self.gate = gate;
        self
    }

    pub fn path(&self) -> &Path {
        self.file.path()
    }
}

impl Store for QuotaFile {
    fn load(&self) -> io::Result<Option<Snapshot>> {
        self.file.load()
    }

    fn save(&self, snapshot: &Snapshot) -> io::Result<()> {
        #[cfg(debug_assertions)]
        if let Some(gate) = &self.gate {
            while gate.try_exists().unwrap_or(false) {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        self.file.save(snapshot)
    }
}

/// The store without `quota.directory`: there are no control keys, so nothing is ever
/// debited and nothing saved.
struct NoQuota;

impl Store for NoQuota {
    fn load(&self) -> io::Result<Option<Snapshot>> {
        Ok(None)
    }

    fn save(&self, _: &Snapshot) -> io::Result<()> {
        Err(io::Error::other("no quota.directory is configured"))
    }
}

/// Creates the quota record while the caller owns the configuration returned by [`load_config`].
pub fn quota_init(config: &Config, reference: &str, tokens: u64) -> anyhow::Result<PathBuf> {
    let file = open_quota_record(config, reference)?;
    ck_quota::initialize(&file, reference, tokens).map_err(|error| match error.kind() {
        io::ErrorKind::AlreadyExists => anyhow::anyhow!(
            "quota record {reference} already exists in {}; use quota top-up or quota reset",
            file.path().display()
        ),
        _ => anyhow::Error::new(error).context(format!("initialize {}", file.path().display())),
    })?;
    Ok(file.path().to_owned())
}

/// Changes an initialized record with both the config and quota files owned until the save completes.
pub fn quota_update(
    db: &Path,
    config_file: &Path,
    reference: &str,
    update: ck_quota::Update,
) -> anyhow::Result<PathBuf> {
    // The service can own its startup quota path even after publishing a different path.
    let store = ConfigStore::open_existing(db).with_context(|| format!("own config database {}", db.display()))?;
    let loaded = store
        .load()
        .map_err(|e| anyhow::anyhow!("load config database {}: {e}", db.display()))?;
    let config = beside(loaded.config, config_file);
    let file = open_quota_record(&config, reference)?;
    ck_quota::update(&file, reference, update).with_context(|| format!("update {}", file.path().display()))?;
    Ok(file.path().to_owned())
}

fn open_quota_record(config: &Config, reference: &str) -> anyhow::Result<QuotaFile> {
    if !config
        .access()
        .control_keys
        .iter()
        .any(|key| key.reference == reference)
    {
        bail!("{reference} is not a ref in access.control-keys");
    }
    let directory = config.quota_directory().context("quota.directory is not configured")?;
    QuotaFile::open(directory)
}

/// The assembled modules of a running service.
pub struct Assembly {
    pub control: Arc<DataControl>,
    writer: Writer,
}

/// Takes the quota lock, loads the last saved image (refusing a corrupt or unknown one),
/// starts the single writer and builds data control. Call inside a Tokio runtime.
pub async fn assemble(config: Arc<Config>) -> anyhow::Result<Assembly> {
    let store: Arc<dyn Store> = match config.quota_directory() {
        Some(directory) => Arc::new(QuotaFile::open(directory)?),
        None => Arc::new(NoQuota),
    };
    start(config, store).await
}

/// [`assemble`] with the e2e suite's save gate ([`SAVE_GATE_ENV`]). Debug builds only.
#[cfg(debug_assertions)]
pub async fn assemble_gated(config: Arc<Config>, save_gate: Option<PathBuf>) -> anyhow::Result<Assembly> {
    let store: Arc<dyn Store> = match config.quota_directory() {
        Some(directory) => Arc::new(QuotaFile::open(directory)?.with_save_gate(save_gate)),
        None => Arc::new(NoQuota),
    };
    start(config, store).await
}

async fn start(config: Arc<Config>, store: Arc<dyn Store>) -> anyhow::Result<Assembly> {
    let (quota, writer) = ck_quota::start(store, Arc::new(TokioClock))
        .await
        .context("load the quota file")?;
    let control = Arc::new(DataControl::new(
        config,
        quota,
        RequestIds::new(RequestIds::DEFAULT_CAPACITY),
    ));
    Ok(Assembly { control, writer })
}

impl Assembly {
    /// The last step of shutdown, after admission stopped and in-flight work settled: drains
    /// the quota writer, including a running blocking save, then releases the file lock.
    /// `Unsaved` when the latest image is not durable. The writer task owns the store, so
    /// the lock is released only after its last save returned.
    pub async fn shutdown(self) -> Result<(), Unsaved> {
        self.writer.shutdown().await
    }
}

pub struct ServeOptions {
    pub management: ck_server::management::api::Options,
    pub local_model: bool,
}

/// Serves `assembly` on [`ck_server::net::listener::host`] and `server.port` until `shutdown`
/// resolves, then stops accepting, lets in-flight responses finish for at most `DRAIN_WITHIN`
/// and cuts the rest, waits for every service-owned finalizer to settle and release its guards, and shuts
/// the stream store down. The quota writer is drained afterwards by [`Assembly::shutdown`].
pub async fn serve(
    config: &Config,
    assembly: &Assembly,
    config_store: Arc<ConfigStore>,
    backend: Arc<CredentialDb>,
    options: ServeOptions,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    listening: Option<tokio::sync::oneshot::Sender<(std::net::SocketAddr, bool)>>,
) -> anyhow::Result<()> {
    // Stored credential documents and config API keys, synthesized as Go's watcher does.
    let scan = backend.scan(config)?;
    let mut credentials = scan.credentials;
    credentials.extend(ck_provider::credentials::from_config(config));
    let read = scan.read;
    tracing::info!(credentials = credentials.len(), "credentials loaded");
    let streams = ck_stream::Config::from_environment().context("the stream store directory")?;
    let streams = ck_stream::Store::open(streams).context("open the stream store")?;
    let runtime = ck_server::Runtime::new(assembly.control.clone(), streams, credentials, backend)?;
    ck_server::install_registry(&runtime);
    // What each file credential was loaded from, for Go-exact management saves.
    runtime.store().note_loaded(&read);
    use ck_server::net::listener;
    let host = listener::host(config);
    let port = config.server().port;
    let socket = listener::bind(host, port).with_context(|| format!("listen on {host}:{port}"))?;
    let socket = tokio::net::TcpListener::from_std(socket)?;
    let tls = listener::tls_acceptor(config)?;
    use ck_server::management::api::Management;
    let management = Management::with_options(runtime.clone(), config_store, options.management);
    let advertiser = discovery::advertise::Advertiser::spawn(runtime.subscribe_config(), host, tls.is_some());
    let notifications = ck_server::management::watching::start(&management);
    let stop_notifications = notifications.cancellation_token();
    let close_management = management.clone();
    let close_runtime = runtime.clone();
    let app = app(&runtime, management.clone());
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    let app = ck_server::net::heap_trim::layer(app);
    let address = socket.local_addr()?;
    runtime.start_model_updater(options.local_model);
    runtime.start_aa_benchmarks();
    runtime.start_auto_refresh();
    if host != config.host {
        eprintln!(
            "cooker: no client key is set, so only this computer is accepted; \
             to accept others, add a client key or set server.host, then restart"
        );
    }
    eprintln!("cooker: listening on {address}");
    if let Some(listening) = listening {
        let _ = listening.send((address, tls.is_some()));
    }
    let debug = ck_server::observability::pprof::Server::start(&runtime, &management);
    let served = listener::serve(socket, app, tls, management.clone(), async move {
        shutdown.await;
        close_runtime.cut_responses_after(drain_limit());
        close_management.begin_shutdown();
        close_runtime.begin_credential_shutdown();
        stop_notifications.cancel();
    })
    .await
    .context("serve");
    debug.shutdown().await;
    advertiser.shutdown().await;
    management.shutdown().await;
    let notified = notifications
        .shutdown()
        .await
        .context("settle credential notification work");
    drop(management);
    let finished = runtime.finish_shutdown().await.context("shut the runtime down");
    served.and(notified).and(finished)
}

/// The real HTTP API, with the dashboard and management as the inference router's fallback.
pub fn app(rt: &Arc<ck_server::Runtime>, management: Arc<ck_server::management::api::Management>) -> axum::Router {
    use ck_server::management::api;
    let app = ck_server::app(rt.clone(), api::router(management.clone()));
    let app = ck_server::net::safe_mode::router(rt, app);
    let app = app.layer(axum::middleware::from_fn(api::cors));
    let app = ck_server::observability::error_log::router(&management, app);
    let app = ck_server::http::body_limit::layer(rt, app);
    ck_server::observability::api::router(rt, app)
}

#[cfg(test)]
mod tests;
