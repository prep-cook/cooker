//! The process log (Go internal/logging/global_logger.go, log_dir_cleaner.go and
//! `util.SetLogLevel`): Go's line format, stdout or a rotating `main.log`, the
//! log-directory size cleaner and the `debug` level switch. The binary's `--log-file`
//! replaces only stdout: `logging-to-file` still writes `main.log` and the cleaner
//! still runs.
//!
//! [`init`] installs the subscriber once; [`configure`] applies a config snapshot
//! and acts only on the settings that changed, as Go's reload does.

use ck_config::gostr::GoStr;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use ck_config::Config;
use tracing::Subscriber;
use tracing_subscriber::filter::{FilterFn, LevelFilter, filter_fn};
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer, Registry, reload};

mod cleaner;
mod format;
mod rotation;

#[cfg(test)]
use cleaner::enforce_size_limit;
pub use cleaner::stop_cleaner;
use cleaner::{Cleaner, start_cleaner};
use format::GoFormat;
#[cfg(test)]
use rotation::backup_name;
pub(crate) use rotation::rotated_at;
use rotation::{RotatingFile, create_dir, prune_process_rotations};

/// lumberjack `MaxSize: 10` (megabytes of 1024 * 1024 bytes).
const MAX_FILE_SIZE: u64 = 10 * 1024 * 1024;
/// Only CLI process rotations are bounded when Go's directory budget is unlimited.
const DEFAULT_PROCESS_ROTATIONS_SIZE: u64 = 32 * 1024 * 1024;
const MAIN_LOG: &str = "main.log";
const CLEANER_INTERVAL: Duration = Duration::from_secs(60);

static OUTPUT: Mutex<Output> = Mutex::new(Output::Stdout);
/// `--log-file`: where stdout output goes instead, kept across config reloads.
static LOG_FILE: OnceLock<PathBuf> = OnceLock::new();
static HOOK: Mutex<Option<Arc<LogHook>>> = Mutex::new(None);
static STATE: Mutex<Option<Applied>> = Mutex::new(None);
static LEVEL: OnceLock<reload::Handle<LevelFilter, Registry>> = OnceLock::new();
/// The running log directory cleaner; replaced on reconfiguration, stopped by
/// [`stop_cleaner`].
static CLEANER: Mutex<Option<Cleaner>> = Mutex::new(None);
/// Set once [`init`] installed the subscriber; [`configure`] does nothing before.
static INSTALLED: AtomicBool = AtomicBool::new(false);
static HOOKS: Mutex<Vec<(u64, Hook)>> = Mutex::new(Vec::new());
static NEXT_HOOK: AtomicU64 = AtomicU64::new(1);

/// One process-log line as Go's logrus hooks see it (the Home app-log forwarder).
pub struct Entry<'a> {
    /// The formatted line, newline included.
    pub line: &'a str,
    /// logrus `Level.String()`: `warning` for WARN.
    pub level: &'static str,
    pub time: chrono::DateTime<chrono::FixedOffset>,
    /// The raw `request_id` field, empty when absent.
    pub request_id: &'a str,
}

pub type Hook = std::sync::Arc<dyn Fn(&Entry<'_>) + Send + Sync>;

/// Go `log.AddHook`: `hook` sees every line written from now on, at the levels the
/// logger writes. Returns the id for [`remove_hook`].
pub fn add_hook(hook: Hook) -> u64 {
    let id = NEXT_HOOK.fetch_add(1, Ordering::SeqCst);
    HOOKS.lock().unwrap_or_else(PoisonError::into_inner).push((id, hook));
    id
}

pub fn remove_hook(id: u64) {
    HOOKS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|(i, _)| *i != id);
}

fn fire_hooks(entry: &Entry<'_>) {
    let hooks: Vec<Hook> = HOOKS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .map(|(_, hook)| hook.clone())
        .collect();
    for hook in hooks {
        hook(entry);
    }
}

/// The settings last applied, compared on every [`configure`].
#[derive(Clone, Copy, PartialEq)]
struct Applied {
    logging_to_file: bool,
    max_total_mb: i64,
    debug: bool,
}

enum Output {
    Stdout,
    ProcessFile(RotatingFile),
    File(RotatingFile),
}

/// Drops every line of the passkey library, at any level and under any `RUST_LOG`: it writes
/// challenges, credential ids and whole browser answers.
fn without_passkey_library() -> FilterFn {
    filter_fn(|metadata| !metadata.target().starts_with("webauthn_rs"))
}

/// What [`init`] installs: the lines that `filter` admits, on `writer`.
fn subscriber<W>(filter: Box<dyn Layer<Registry> + Send + Sync>, writer: W) -> impl Subscriber + Send + Sync
where
    W: for<'w> MakeWriter<'w> + Send + Sync + 'static,
{
    let format = tracing_subscriber::fmt::layer()
        .event_format(GoFormat)
        .with_writer(writer);
    tracing_subscriber::registry()
        .with(filter)
        .with(without_passkey_library())
        .with(format)
}

/// Go `SetupBaseLogger`: Go's line format on stdout at info level. A set `RUST_LOG`
/// replaces the level switch with its filter. Later calls are no-ops.
pub fn init() {
    let filter = match EnvFilter::try_from_default_env() {
        Ok(env) => env.boxed(),
        Err(_) => {
            let (level, handle) = reload::Layer::new(LevelFilter::INFO);
            let _ = LEVEL.set(handle);
            level.boxed()
        }
    };
    if subscriber(filter, GlobalWriter).try_init().is_ok() {
        INSTALLED.store(true, Ordering::SeqCst);
    }
}

/// Go's TUI `LogHook` (internal/tui/loghook.go): every formatted log line, the
/// newest kept when full (Go drops the oldest buffered line).
pub struct LogHook {
    lines: Mutex<VecDeque<String>>,
    capacity: usize,
    ready: tokio::sync::Notify,
}

impl LogHook {
    fn push(&self, line: String) {
        let mut lines = self.lines.lock().unwrap_or_else(PoisonError::into_inner);
        if lines.len() >= self.capacity {
            lines.pop_front();
        }
        lines.push_back(line);
        drop(lines);
        self.ready.notify_one();
    }

    /// The next line, waiting for one.
    pub async fn next(&self) -> String {
        loop {
            if let Some(line) = self.lines.lock().unwrap_or_else(PoisonError::into_inner).pop_front() {
                return line;
            }
            self.ready.notified().await;
        }
    }
}

/// The standalone TUI's log capture (Go `log.AddHook(hook)` with the logger output set
/// to `io.Discard`): every line also goes to the returned hook, and stdout output is
/// dropped until [`release`]. Output to `main.log` continues.
pub fn capture(capacity: usize) -> Arc<LogHook> {
    let hook = Arc::new(LogHook {
        lines: Mutex::new(VecDeque::new()),
        capacity: capacity.max(1),
        ready: tokio::sync::Notify::new(),
    });
    *HOOK.lock().unwrap_or_else(PoisonError::into_inner) = Some(hook.clone());
    hook
}

/// Ends [`capture`]: lines go to stdout again.
pub fn release() {
    *HOOK.lock().unwrap_or_else(PoisonError::into_inner) = None;
}

/// Go `ConfigureLogOutput` (when `logging-to-file` or `logs-max-total-size-mb`
/// changed) and `SetLogLevel` (when `debug` changed), from the first call on.
/// Without [`init`] (libraries, tests) the process log is not ours to redirect.
pub fn configure(cfg: &Config) {
    if !INSTALLED.load(Ordering::SeqCst) {
        return;
    }
    let next = Applied {
        logging_to_file: logs_setting(cfg, "logging-to-file").and_then(serde_yaml_ng::Value::as_bool) == Some(true),
        max_total_mb: logs_setting(cfg, "logs-max-total-size-mb")
            .and_then(serde_yaml_ng::Value::as_i64)
            .unwrap_or(0),
        debug: logs_setting(cfg, "debug").and_then(serde_yaml_ng::Value::as_bool) == Some(true),
    };
    let mut state = STATE.lock().unwrap_or_else(PoisonError::into_inner);
    let previous = *state;
    *state = Some(next);
    drop(state);
    let output_changed =
        previous.is_none_or(|p| p.logging_to_file != next.logging_to_file || p.max_total_mb != next.max_total_mb);
    if output_changed && let Err(error) = configure_output(&resolve_log_dir(cfg), next) {
        tracing::error!("failed to reconfigure log output: {error}");
    }
    if previous.is_none_or(|p| p.debug != next.debug) {
        set_level(next.debug);
    }
}

fn logs_setting<'a>(cfg: &'a Config, key: &str) -> Option<&'a serde_yaml_ng::Value> {
    cfg.document.get("observability")?.get("logs")?.get(key)
}

/// Opt-in replacement for stdout, kept across config reloads: lines that would go
/// to stdout go to `path` instead, while `logging-to-file` still selects `main.log`
/// and its cleaner. Uses the existing synchronous 10 MiB rotation: one fd, no new
/// thread, timer or per-request work.
pub fn set_log_file(path: PathBuf) -> io::Result<()> {
    let path = std::path::absolute(path)?;
    let mut file = RotatingFile {
        path: path.clone(),
        file: None,
        size: 0,
        // The loaded config chooses the budget, before any server/login runs.
        rotation_budget: None,
    };
    file.open_existing_or_new(0, MAX_FILE_SIZE)?;
    LOG_FILE
        .set(path)
        .map_err(|_| io::Error::other("log file already set"))?;
    *OUTPUT.lock().unwrap_or_else(PoisonError::into_inner) = Output::ProcessFile(file);
    Ok(())
}

fn configure_output(dir: &Path, applied: Applied) -> io::Result<()> {
    let mut output = OUTPUT.lock().unwrap_or_else(PoisonError::into_inner);
    let rotation_budget = (applied.max_total_mb <= 0).then_some(DEFAULT_PROCESS_ROTATIONS_SIZE);
    if applied.logging_to_file
        && let Some(path) = LOG_FILE.get()
        && let Some(budget) = rotation_budget
    {
        prune_process_rotations(path, budget);
    }
    let protected = if applied.logging_to_file {
        create_dir(dir)
            .map_err(|e| io::Error::new(e.kind(), format!("logging: failed to create log directory: {e}")))?;
        let path = dir.join(MAIN_LOG);
        *output = Output::File(RotatingFile {
            path: path.clone(),
            file: None,
            size: 0,
            rotation_budget: None,
        });
        Some(std::path::absolute(path)?)
    } else if let Some(path) = LOG_FILE.get() {
        let mut file = RotatingFile {
            path: path.clone(),
            file: None,
            size: 0,
            rotation_budget,
        };
        file.open_existing_or_new(0, MAX_FILE_SIZE)?;
        *output = Output::ProcessFile(file);
        Some(path.clone())
    } else {
        *output = Output::Stdout;
        None
    };
    drop(output);
    start_cleaner(dir, applied.max_total_mb, protected);
    Ok(())
}

/// Go `SetLogLevel`: debug or info, announced when it changes.
fn set_level(enabled: bool) {
    let Some(handle) = LEVEL.get() else { return };
    let next = if enabled { LevelFilter::DEBUG } else { LevelFilter::INFO };
    let Some(current) = handle.clone_current() else { return };
    if current == next {
        return;
    }
    let _ = handle.modify(|level| *level = next);
    let name = |l: LevelFilter| l.to_string().go_lower();
    tracing::info!(
        "log level changed from {} to {} (debug={})",
        name(current),
        name(next),
        enabled
    );
}

/// Go `ResolveLogDirectory`: `$CK_WRITABLE_PATH/logs`, else `logs` when it is a writable
/// directory, else `<auth-dir>/logs`.
pub fn resolve_log_dir(cfg: &Config) -> PathBuf {
    if let Ok(v) = std::env::var("CK_WRITABLE_PATH")
        && !v.trim().is_empty()
    {
        return Path::new(v.trim()).join("logs");
    }
    let local = Path::new("logs");
    let writable = local.is_dir() && {
        let probe = local.join(".perm_test");
        let ok = File::create(&probe).is_ok();
        let _ = std::fs::remove_file(&probe);
        ok
    };
    if writable || cfg.auth_dir.as_os_str().is_empty() {
        return local.to_owned();
    }
    cfg.auth_dir.join("logs")
}

/// Writes each formatted event, whole, to the current output.
struct GlobalWriter;

struct OutputGuard(MutexGuard<'static, Output>);

impl<'a> MakeWriter<'a> for GlobalWriter {
    type Writer = OutputGuard;

    fn make_writer(&'a self) -> OutputGuard {
        OutputGuard(OUTPUT.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl Write for OutputGuard {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // tracing writes each formatted event in one call.
        let hooked = HOOK.lock().unwrap_or_else(PoisonError::into_inner).clone();
        if let Some(hook) = &hooked {
            hook.push(String::from_utf8_lossy(buf).trim_end_matches(['\n', '\r']).to_owned());
        }
        match &mut *self.0 {
            Output::Stdout | Output::ProcessFile(_) if hooked.is_some() => Ok(buf.len()),
            Output::Stdout => io::stdout().write(buf),
            Output::ProcessFile(file) | Output::File(file) => file.write(buf, MAX_FILE_SIZE),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut *self.0 {
            Output::Stdout => io::stdout().flush(),
            Output::ProcessFile(file) | Output::File(file) => file.file.as_mut().map_or(Ok(()), Write::flush),
        }
    }
}

#[cfg(test)]
#[path = "logging_url_tests.rs"]
mod url_tests;

#[cfg(test)]
mod tests;
