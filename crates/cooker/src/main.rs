mod cli;
#[cfg(test)]
use cli::parse_args;
#[cfg(test)]
#[path = "../tests/support/catalog_sources.rs"]
mod catalog_sources_test;
mod config_cli;
mod login;
use cooker::discovery;
mod dotenv;
mod management_client;
mod management_key;
#[cfg(test)]
#[path = "../tests/support/operator.rs"]
mod operator_test;
mod tui;

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use ck_config::Config;
#[cfg(test)]
use ck_server::net::listener::bind;
use ck_server::store::config_store::ConfigStore;
use ck_server::store::credential_store::CredentialDb;
use clap::builder::NonEmptyStringValueParser;
use clap::{ArgAction, Parser, Subcommand};
use cooker::FirstImport;
#[cfg(test)]
use cooker::load_config;

/// Same strings as the management `X-Ck-*` headers.
const VERSION: &str = concat!("cooker-", env!("CARGO_PKG_VERSION"));
const COMMIT: &str = match option_env!("CK_COMMIT") {
    Some(v) => v,
    None => "none",
};
const BUILD_DATE: &str = match option_env!("CK_BUILD_DATE") {
    Some(v) => v,
    None => "unknown",
};

/// The server's command-line flags.
#[derive(Clone, Parser)]
#[command(
    version,
    about,
    after_help = "Config commands: config import FILE | config export [--secrets] [-o FILE] | config validate [FILE] | config backup FILE | config listener\nUse config --help for details."
)]
struct Args {
    /// The config file a first start imports into the config database (default
    /// ./config.yaml; without that file the first start uses defaults and port 8317);
    /// later starts do not read it.
    #[arg(long, global = true, default_value = "")]
    config: String,
    /// The config database (default: cooker.db beside the config file, or CK_DB).
    #[arg(long, global = true, default_value = "")]
    db: String,
    /// Write process logs to this file (10 MiB rotation), without a shell wrapper.
    #[arg(long, global = true)]
    log_file: Option<PathBuf>,
    /// Change to this directory first, before reading .env or relative paths.
    #[arg(long, global = true)]
    working_dir: Option<PathBuf>,
    /// Log in to Claude using browser OAuth and PKCE.
    #[arg(long)]
    claude_login: bool,
    /// Login to Codex using OAuth
    #[arg(long)]
    codex_login: bool,
    /// Login to Codex using device code flow
    #[arg(long)]
    codex_device_login: bool,
    /// Don't open browser automatically for OAuth
    #[arg(long)]
    no_browser: bool,
    /// Override OAuth callback port (defaults to provider-specific port)
    #[arg(long, default_value_t = 0)]
    oauth_callback_port: u16,
    /// Login to Antigravity using OAuth
    #[arg(long)]
    antigravity_login: bool,
    /// Login to Kimi (.com) using OAuth
    #[arg(long)]
    kimi_login: bool,
    /// Login to Kimi.ai using OAuth
    #[arg(long)]
    kimi_ai_login: bool,
    /// Login to xAI using OAuth
    #[arg(long)]
    xai_login: bool,
    /// Login to Devin using OAuth
    #[arg(long)]
    devin_login: bool,
    /// Login to Meta using OAuth
    #[arg(long)]
    meta_login: bool,
    /// Discover local AI gateways and cooker instances on the LAN
    #[arg(long)]
    discover: bool,
    /// Timeout in seconds for LAN discovery (default 3s)
    #[arg(long, default_value_t = 3)]
    discover_timeout: i64,
    /// Output discovered gateways in JSON format
    #[arg(long)]
    discover_json: bool,
    /// DNS-SD service type for LAN discovery (default _ai-gateway._tcp)
    #[arg(long, default_value = "")]
    discover_service_type: String,
    /// Comma-separated interface names to scan during LAN discovery
    #[arg(long, action = ArgAction::Append)]
    discover_include: Vec<String>,
    /// Comma-separated interface names to skip during LAN discovery
    #[arg(long, action = ArgAction::Append)]
    discover_exclude: Vec<String>,
    /// Import Vertex service account key JSON file
    #[arg(long, value_parser = NonEmptyStringValueParser::new())]
    vertex_import: Option<String>,
    /// Prefix for Vertex model namespacing (use with --vertex-import)
    #[arg(long, default_value = "")]
    vertex_import_prefix: String,
    /// Bind Sign in with ChatGPT (SIWC) credentials to a Codex credential file
    #[arg(long, value_parser = NonEmptyStringValueParser::new())]
    siwc_bind: Option<String>,
    /// Management password accepted from loopback clients only.
    #[arg(long, global = true, hide = true, default_value = "")]
    password: String,
    /// Start with terminal management UI
    #[arg(long)]
    tui: bool,
    /// In TUI mode, start an embedded local server
    #[arg(long)]
    standalone: bool,
    /// Base URL of remote management API for TUI/config clients (e.g. https://proxy.example.com)
    #[arg(long, global = true)]
    management_base_url: Option<String>,
    /// Use embedded model catalogs for empty model catalog sources, skipping their remote updates
    #[arg(long)]
    local_model: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Clone, Subcommand)]
enum Command {
    /// Import, export, validate or back up the SQLite config.
    Config {
        #[command(subcommand)]
        command: config_cli::Command,
    },
    /// Offline control-key quota commands; the service must not be running.
    Quota {
        #[command(subcommand)]
        command: Quota,
    },
}

#[derive(Clone, Subcommand)]
enum Quota {
    /// Create a record with its first balance. An existing record is refused.
    Init {
        /// The control-key record reference (`access.control-keys[].ref`).
        #[arg(long = "ref")]
        reference: String,
        /// The balance in tokens.
        #[arg(long)]
        tokens: u64,
    },
    /// Add tokens to an initialized record.
    TopUp(QuotaUpdateArgs),
    /// Set the balance of an initialized record, including to zero.
    Reset(QuotaUpdateArgs),
}

#[derive(Clone, clap::Args)]
struct QuotaUpdateArgs {
    /// The control-key record reference (`access.control-keys[].ref`).
    #[arg(long = "ref")]
    reference: String,
    /// The amount in tokens.
    #[arg(long)]
    tokens: u64,
}

/// Go's `discover` subcommand flag set.
#[derive(Parser)]
#[command(name = "discover")]
struct DiscoverArgs {
    /// Discovery timeout in seconds
    #[arg(long, default_value_t = 3)]
    timeout: i64,
    /// Output in JSON format
    #[arg(long)]
    json: bool,
    /// DNS-SD service type (default _ai-gateway._tcp)
    #[arg(long, default_value = "")]
    service_type: String,
    /// Configure File Path
    #[arg(long, default_value = "")]
    config: String,
    /// Comma-separated interface names to scan (overrides default physical LAN filter)
    #[arg(long, action = ArgAction::Append)]
    include: Vec<String>,
    /// Comma-separated interface names to skip
    #[arg(long, action = ArgAction::Append)]
    exclude: Vec<String>,
}

/// A personal proxy spends its time waiting on upstreams, so two workers serve hundreds
/// of requests per second, and each extra worker can hold its own glibc arena. The
/// blocking pool keeps tokio's default ceiling (512): its threads start on demand and
/// exit after 10 idle seconds.
fn runtime(config: Option<&Config>) -> io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads(config))
        .enable_all()
        .build()
}

/// `TOKIO_WORKER_THREADS`, else `worker-threads` in `config` (read once at start), else
/// the smaller of the CPU count and 2.
fn worker_threads(config: Option<&Config>) -> usize {
    let positive = |n: u64| usize::try_from(n).ok().filter(|n| *n > 0);
    if let Ok(raw) = std::env::var("TOKIO_WORKER_THREADS") {
        match raw.trim().parse().ok().and_then(positive) {
            Some(n) => return n,
            None => tracing::warn!("ignoring TOKIO_WORKER_THREADS={raw:?}: not a positive number"),
        }
    }
    let configured = config
        .and_then(|c| c.document.get("worker-threads")?.as_u64())
        .and_then(positive);
    configured.unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get().min(2)))
}

/// Waits for Ctrl+C or SIGTERM, Go's `signal.NotifyContext(SIGINT, SIGTERM)`.
/// The log line is a stable contract: the container gate requires it to tell a
/// stop from a server that exited on its own.
fn shutdown_signal() -> impl std::future::Future<Output = ()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).expect("install the SIGTERM handler");
    let mut int = signal(SignalKind::interrupt()).expect("install the SIGINT handler");
    async move {
        let name = tokio::select! {
            _ = int.recv() => "SIGINT",
            _ = term.recv() => "SIGTERM",
        };
        tracing::info!("shutdown signal received: {name}");
        eprintln!("cooker: shutting down");
    }
}

fn cloud_config_present(store: &ConfigStore, config: &Config) -> bool {
    let (present, message) = if store.is_empty().unwrap_or(true) {
        (
            false,
            "Cloud deploy mode: No configuration detected; standing by for configuration",
        )
    } else if config.port == 0 {
        (
            false,
            "Cloud deploy mode: Configuration is empty or invalid; standing by for valid configuration",
        )
    } else {
        (true, "Cloud deploy mode: Configuration detected; starting service")
    };
    tracing::info!("{message}");
    present
}

/// Go `cmd.WaitForCloudDeploy`.
async fn wait_for_cloud_deploy() {
    let shutdown = shutdown_signal();
    tracing::info!(
        "Cloud deploy mode: No config found; standing by for configuration. API server is not started. Press Ctrl+C to exit."
    );
    shutdown.await;
    tracing::info!("Cloud deploy mode: Shutdown signal received; exiting");
}

fn main() -> std::process::ExitCode {
    use std::process::ExitCode;
    ck_server::observability::logging::init();
    match cli::cli() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {error:#}");
            if error.is::<login::CallbackPortInUse>() {
                ExitCode::from(13)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

async fn run(args: Args, config_store: Arc<ConfigStore>, mut config: Config) -> anyhow::Result<()> {
    let cloud = std::env::var("CK_DEPLOY").is_ok_and(|v| v == "cloud");
    let config_present = !cloud || cloud_config_present(&config_store, &config);
    let backend = initialize_credentials(config_store.clone(), &mut config)?;
    // Go ConfigureLogOutput and SetLogLevel, before any login command.
    ck_server::observability::logging::configure(&config);
    tracing::info!(commit = COMMIT, built = BUILD_DATE, "{VERSION}");
    if login::command_mode(&args) {
        return login::command(&args, &config, backend).await.map(|_| ());
    }
    if !config_present {
        wait_for_cloud_deploy().await;
        return Ok(());
    }
    if args.local_model {
        tracing::info!("local model mode: empty model catalog sources use embedded catalogs");
    }
    if args.standalone {
        return standalone_tui(config, config_store, backend, args.password, args.local_model).await;
    }
    serve(
        config,
        config_store,
        backend,
        args.password,
        args.local_model,
        shutdown_signal(),
        None,
    )
    .await
}

/// Go's TUI client mode: a pure management client; the server runs elsewhere.
async fn remote_tui(base: String, password: String) -> anyhow::Result<()> {
    tokio::task::spawn_blocking(move || tui::run(&base, &password, None, io::stdout()))
        .await
        .context("join remote TUI")?
        .context("run remote TUI")
}

fn tui_client_base_url(db: &Path, config_file: &Path, first: FirstImport) -> anyhow::Result<String> {
    if db.try_exists()? {
        let store = ConfigStore::open_published(db).context("open published TUI configuration")?;
        let loaded = store
            .load()
            .map_err(|error| anyhow::anyhow!("load published TUI configuration: {error}"))?;
        return Ok(resolve_management_base_url("", &loaded.config));
    }
    // With no published database, the YAML is only a source for the client address.
    match std::fs::read_to_string(config_file) {
        Ok(text) => {
            use ck_config::resources;
            let (config, _) = resources::config(&resources::import_yaml(&text)?)
                .map_err(|error| anyhow::anyhow!("invalid TUI configuration: {error}"))?;
            Ok(resolve_management_base_url("", &config))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound && !matches!(first, FirstImport::Required) => {
            Ok(management_base_url("", "", 0))
        }
        Err(error) => Err(error).with_context(|| format!("read TUI configuration {}", config_file.display())),
    }
}

/// Go `resolveManagementBaseURL`: the flag, then `remote-management.base-url`, then
/// the local server's port (8317 when unset).
fn resolve_management_base_url(flag: &str, config: &Config) -> String {
    let configured = config
        .document
        .get("management")
        .and_then(|m| m.get("base-url"))
        .and_then(serde_yaml_ng::Value::as_str)
        .unwrap_or_default();
    management_base_url(flag, configured, i64::from(config.port))
}

fn management_base_url(flag: &str, configured: &str, port: i64) -> String {
    for url in [flag, configured] {
        if !url.trim().is_empty() {
            return url.trim().to_owned();
        }
    }
    format!("http://127.0.0.1:{}", if port > 0 { port } else { 8317 })
}

/// Go's standalone TUI points stdout and stderr at /dev/null while it runs and draws on
/// the original stdout; dropping this restores both.
struct QuietStdio {
    out: std::os::fd::OwnedFd,
    err: std::os::fd::OwnedFd,
}

impl QuietStdio {
    /// Silences fds 1 and 2; returns the guard and a handle on the original stdout.
    fn start() -> io::Result<(Self, std::fs::File)> {
        use std::os::fd::{AsRawFd, BorrowedFd};
        io::Write::flush(&mut io::stdout())?;
        let null = std::fs::OpenOptions::new().write(true).open("/dev/null")?;
        // SAFETY: the standard descriptors stay open; this guard restores their targets.
        let guard = unsafe {
            Self {
                out: BorrowedFd::borrow_raw(1).try_clone_to_owned()?,
                err: BorrowedFd::borrow_raw(2).try_clone_to_owned()?,
            }
        };
        let tty = guard.out.try_clone()?;
        // SAFETY: dup2 redirects only stdout/stderr; guard drop also covers partial failure.
        if unsafe { libc::dup2(null.as_raw_fd(), 1) } < 0 || unsafe { libc::dup2(null.as_raw_fd(), 2) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((guard, tty.into()))
    }
}

impl Drop for QuietStdio {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd as _;
        // SAFETY: restores the saved standard descriptors, closed by OwnedFd afterwards.
        unsafe {
            libc::dup2(self.out.as_raw_fd(), 1);
            libc::dup2(self.err.as_raw_fd(), 2);
        }
    }
}

fn standalone_password(password: String) -> anyhow::Result<String> {
    use base64::Engine as _;
    if !password.is_empty() {
        return Ok(password);
    }
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| anyhow::anyhow!("could not generate standalone TUI management key"))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

/// The standalone TUI owns its local server; return only after it has settled.
async fn standalone_tui(
    config: Config,
    config_store: Arc<ConfigStore>,
    backend: Arc<CredentialDb>,
    password: String,
    local_model: bool,
) -> anyhow::Result<()> {
    let password = standalone_password(password)?;
    let (quiet, out) = QuietStdio::start().context("prepare standalone TUI terminal")?;
    let hook = ck_server::observability::logging::capture(2000);
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let shutdown = async {
        let _ = stopped.await;
    };
    let (listening, listener) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(serve(
        config,
        config_store,
        backend,
        password.clone(),
        local_model,
        shutdown,
        Some(listening),
    ));
    let result = async {
        let address = listener.await.context("embedded TUI server did not bind")?;
        let base = standalone_base_url(address).map_err(anyhow::Error::msg)?;
        anyhow::ensure!(
            tui::wait_ready(&base, &password).await,
            "embedded TUI server is not ready"
        );
        tokio::task::spawn_blocking(move || tui::run(&base, &password, Some(hook), out))
            .await
            .context("join standalone TUI")?
            .context("run standalone TUI")
    }
    .await;
    drop(quiet);
    ck_server::observability::logging::release();
    let _ = stop.send(());
    server
        .await
        .context("join embedded TUI server")?
        .context("embedded TUI server")?;
    result
}

fn initialize_credentials(store: Arc<ConfigStore>, config: &mut Config) -> anyhow::Result<Arc<CredentialDb>> {
    let backend = CredentialDb::initialize(store)?;
    config.auth_dir = backend.auth_dir();
    Ok(backend)
}

/// The standalone TUI's server address: the bound one, or loopback for a wildcard bind.
/// The local password works only from loopback, so other hosts are refused, and so is
/// TLS, which would need the server certificate to be trusted for that address.
fn standalone_base_url((addr, tls): (SocketAddr, bool)) -> Result<String, String> {
    if tls {
        return Err("the standalone TUI does not support server.tls; turn it off or run the TUI as a client".into());
    }
    let ip = match addr.ip() {
        std::net::IpAddr::V4(ip) if ip.is_unspecified() => Ipv4Addr::LOCALHOST.into(),
        std::net::IpAddr::V6(ip) if ip.is_unspecified() => Ipv6Addr::LOCALHOST.into(),
        ip if ip.is_loopback() => ip,
        ip => {
            return Err(format!(
                "the standalone TUI needs a loopback or wildcard host, not {ip}; run the TUI as a client"
            ));
        }
    };
    Ok(format!("http://{}", SocketAddr::new(ip, addr.port())))
}

/// `listening` (standalone TUI only) receives the bound address and whether TLS is on.
async fn serve(
    config: Config,
    config_store: Arc<ConfigStore>,
    backend: Arc<CredentialDb>,
    password: String,
    local_model: bool,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    listening: Option<tokio::sync::oneshot::Sender<(SocketAddr, bool)>>,
) -> anyhow::Result<()> {
    // Without a written host the listener then accepts this computer only and says so.
    if config.open_access() && ck_server::net::listener::host(&config) == config.host {
        tracing::warn!("access.api-keys and access.control-keys are empty; anyone may call");
    }
    let config = Arc::new(config);
    #[cfg(debug_assertions)]
    let assembly = cooker::assemble_gated(
        config.clone(),
        std::env::var_os(cooker::SAVE_GATE_ENV).map(PathBuf::from),
    )
    .await?;
    #[cfg(not(debug_assertions))]
    let assembly = cooker::assemble(config.clone()).await?;
    let options = cooker::ServeOptions {
        management: ck_server::management::api::Options {
            local_password: password,
            standalone: listening.is_some(),
            ..Default::default()
        },
        local_model,
    };
    let served = cooker::serve(&config, &assembly, config_store, backend, options, shutdown, listening).await;
    let saved = assembly
        .shutdown()
        .await
        .map_err(|unsaved| anyhow::anyhow!("quota not saved at shutdown: {unsaved:?}"));
    if let Err(error) = tokio::task::spawn_blocking(ck_server::observability::logging::stop_cleaner).await {
        tracing::error!("log directory cleaner did not stop: {error}");
    }
    served.and(saved)
}

#[cfg(test)]
#[path = "main_tests/mod.rs"]
mod tests;
