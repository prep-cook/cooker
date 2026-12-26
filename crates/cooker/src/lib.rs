//! The assembly layer: reads the config, builds data control and the HTTP boundary (ck-server),
//! and owns the start and shutdown order: listener stop, in-flight finalizers ([`serve`]), then
//! the quota writer ([`Assembly::shutdown`]).

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use ck_config::Config;
use ck_data_control::{DataControl, RequestIds};
use ck_quota::{Store, TokioClock, Unsaved, Writer};
use ck_server::store::config_store::ConfigStore;
use ck_server::store::credential_store::CredentialDb;

pub mod discovery;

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
/// A required import that is missing fails before a new database file is created.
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
    Ok((store, loaded.config))
}

/// Holds every save while the file `gate` exists ([`SAVE_GATE_ENV`]).
#[cfg(debug_assertions)]
struct Gated {
    store: Arc<ConfigStore>,
    gate: PathBuf,
}

#[cfg(debug_assertions)]
impl Store for Gated {
    fn load(&self) -> io::Result<ck_quota::Image> {
        Store::load(&*self.store)
    }

    fn save(&self, image: &ck_quota::Image) -> io::Result<()> {
        while self.gate.try_exists().unwrap_or(false) {
            std::thread::sleep(Duration::from_millis(10));
        }
        Store::save(&*self.store, image)
    }
}

/// The assembled modules of a running service.
pub struct Assembly {
    pub control: Arc<DataControl>,
    writer: Writer,
}

/// Loads what the client keys used (refusing records it cannot read), starts the single writer
/// and builds data control. Call inside a Tokio runtime.
pub async fn assemble(config: Arc<Config>, store: Arc<ConfigStore>) -> anyhow::Result<Assembly> {
    start(config, store).await
}

/// [`assemble`] with the e2e suite's save gate ([`SAVE_GATE_ENV`]). Debug builds only.
#[cfg(debug_assertions)]
pub async fn assemble_gated(
    config: Arc<Config>,
    store: Arc<ConfigStore>,
    save_gate: Option<PathBuf>,
) -> anyhow::Result<Assembly> {
    match save_gate {
        Some(gate) => start(config, Arc::new(Gated { store, gate })).await,
        None => start(config, store).await,
    }
}

async fn start(config: Arc<Config>, store: Arc<dyn Store>) -> anyhow::Result<Assembly> {
    let (quota, writer) = ck_quota::start(store, Arc::new(TokioClock))
        .await
        .context("load the usage of the client keys")?;
    let control = Arc::new(DataControl::new(
        config,
        quota,
        RequestIds::new(RequestIds::DEFAULT_CAPACITY),
    ));
    Ok(Assembly { control, writer })
}

impl Assembly {
    /// The last step of shutdown, after admission stopped and in-flight work settled: drains
    /// the quota writer, including a running blocking save. `Unsaved` when the latest image is
    /// not durable. The writer task holds the store, so the database is given up only after its
    /// last save returned.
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
