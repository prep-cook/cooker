//! One recorded credential scenario, running: its files, runtime and server.

use super::*;
use crate::management::api::{Management, Options};
use ck_provider::claude::ClaudeExecutor;
use ck_provider::executors::Executors;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

pub(super) struct Replay {
    dir: PathBuf,
    /// Stands for `/fixture-root` in the recording.
    pub(super) root: PathBuf,
    pub(super) log_dir: PathBuf,
    pub(super) store: Arc<ConfigStore>,
    pub(super) rt: Arc<crate::Runtime>,
    pub(super) base: String,
    server: tokio::task::JoinHandle<()>,
    /// Each side's credential name for an auth index.
    pub(super) go_names: HashMap<String, String>,
    pub(super) rust_names: HashMap<String, String>,
    pub(super) echo_url: String,
    echo_server: Option<tokio::task::JoinHandle<()>>,
    cfg_id: String,
    pub(super) last_cursor: String,
}

impl Replay {
    pub(super) async fn start(scenario: &Value, hash: &str) -> Self {
        let name = scenario["name"].as_str().unwrap();
        let dir = std::env::temp_dir().join(format!("cooker-creds-{name}-{}", std::process::id()));
        let root = dir.join("fixture-root");
        let log_dir = root.join("logs");
        let (store, cfg) = stage(scenario, &root, hash);
        let rt = load_runtime(scenario, &cfg);
        let state = management(&rt, &store, &root, &log_dir);
        let (base, server) = super::access::serve(state).await;
        // index -> name, for each side.
        let go_names: HashMap<String, String> = scenario["indexes"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(n, i)| (i.as_str().unwrap().to_owned(), n.clone()))
            .collect();
        let rust_names: HashMap<String, String> = rt
            .store()
            .snapshot()
            .iter()
            .map(|c| (credentials::auth_index(c), rust_name(c)))
            .collect();
        // Go's generator keeps the last config credential it registered.
        let cfg_id = rt
            .store()
            .snapshot()
            .iter()
            .rfind(|c| matches!(c.source, Source::Config { .. }))
            .map(|c| c.id.clone())
            .unwrap_or_default();
        let (echo_url, echo_server) = if scenario["echo"] == true {
            let (url, handle) = echo::serve().await;
            (url, Some(handle))
        } else {
            ("http://echo.invalid".to_owned(), None)
        };
        Replay {
            dir,
            root,
            log_dir,
            store,
            rt,
            base,
            server,
            go_names,
            rust_names,
            echo_url,
            echo_server,
            cfg_id,
            last_cursor: "no-cursor".to_owned(),
        }
    }

    /// What the recording did before sending `step`.
    pub(super) async fn prepare(&self, step: &Value) {
        if let Some(ms) = step["sleep_ms"].as_u64() {
            tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
        }
        if let Some(file) = step.get("append_log") {
            put_log(&self.log_dir, file, true);
        }
    }

    /// Fills the recording's placeholders with this side's values.
    pub(super) fn resolve(&self, text: &str) -> String {
        let mut text = text.replace("$ECHO", &self.echo_url).replace("$CFGID", &self.cfg_id);
        for (index, name) in &self.rust_names {
            text = text.replace(&format!("$INDEX({name})"), index);
        }
        text
    }

    /// Names the indexes of credentials added since the start.
    pub(super) fn index_new(&mut self) {
        for c in self.rt.store().snapshot().iter() {
            self.rust_names
                .entry(credentials::auth_index(c))
                .or_insert_with(|| rust_name(c));
        }
    }

    pub(super) fn stop(self) {
        self.server.abort();
        if let Some(echo) = self.echo_server {
            echo.abort();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn rust_name(c: &Credential) -> String {
    match &c.source {
        Source::File(p) => p.file_name().unwrap().to_string_lossy().into_owned(),
        Source::Config { .. } | Source::Runtime => c.id.clone(),
    }
}

/// Writes the scenario's auth and log files under `root` and imports its config.
fn stage(scenario: &Value, root: &Path, hash: &str) -> (Arc<ConfigStore>, Config) {
    let auth = root.join("auth");
    std::fs::create_dir_all(&auth).unwrap();
    for (file, body) in scenario["auth_files"].as_object().unwrap() {
        std::fs::write(auth.join(file), body.as_str().unwrap()).unwrap();
    }
    let log_dir = root.join("logs");
    for file in scenario["log_files"].as_array().into_iter().flatten() {
        std::fs::create_dir_all(&log_dir).unwrap();
        put_log(&log_dir, file, false);
    }
    let yaml = scenario["yaml"]
        .as_str()
        .unwrap()
        .replace("$HASH", hash)
        .replace("$AUTH", &auth.display().to_string());
    let store = Arc::new(ConfigStore::memory_with(&crate::testing::without_auth_dir(&yaml)));
    let mut cfg = store.load().unwrap().config;
    cfg.auth_dir = auth;
    (store, cfg)
}

/// The runtime over the staged credentials, as the binary loads them.
fn load_runtime(scenario: &Value, cfg: &Config) -> Arc<crate::Runtime> {
    let name = scenario["name"].as_str().unwrap();
    let scan = credentials::scan_auth_dir(cfg);
    let mut loaded = scan.credentials;
    loaded.extend(credentials::from_config(cfg));
    let rt = crate::testing::management_runtime(
        cfg.clone(),
        loaded,
        Executors {
            claude: ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
            codex: Default::default(),
            devices: Default::default(),
            openai: Default::default(),
            google: Default::default(),
        },
    );
    // As the binary records what it loaded.
    rt.store()
        .note_loaded(&rt.store().credential_backend().scan(&rt.config()).unwrap().read);
    // Runtime-only credentials, registered as the `/v1/ws` relay does.
    for id in scenario["runtime_auths"].as_array().into_iter().flatten() {
        let id = id.as_str().unwrap();
        assert!(rt.store().add_runtime(Credential::relay_session(id)));
        // Go seeds a fileless auth's index from its ID.
        let added = rt.store().get(id).unwrap();
        assert_eq!(
            json!(credentials::auth_index(&added)),
            scenario["indexes"][id],
            "{name}: auth_index"
        );
    }
    rt
}

fn management(rt: &Arc<crate::Runtime>, store: &Arc<ConfigStore>, root: &Path, log_dir: &Path) -> Arc<Management> {
    let options = Options {
        management_password: Some(String::new()),
        log_dir: Some(log_dir.to_owned()),
        // Go parsed log line timestamps in UTC: the generator runs with TZ=UTC.
        log_zone: chrono::FixedOffset::east_opt(0),
        ..Options::default()
    };
    // Empty retention of this scenario's own, so log downloads fall back to the recorded files.
    std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
        .create(root.join("observations"))
        .unwrap();
    let retention = crate::observability::capture::dispatcher::Dispatcher::fixture(root, &rt.config());
    assert!(rt.observation.set(retention).is_ok());
    Management::with_options(rt.clone(), store.clone(), options)
}

/// Writes or appends a fixture log file and sets Go's fixed mtime
/// (`logEpoch + mtime` seconds).
fn put_log(dir: &Path, file: &Value, append: bool) {
    use std::io::Write;
    let path = dir.join(file["name"].as_str().unwrap());
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(append)
        .truncate(!append)
        .open(&path)
        .unwrap();
    f.write_all(file["text"].as_str().unwrap().as_bytes()).unwrap();
    let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000 + file["mtime"].as_u64().unwrap());
    f.set_modified(at).unwrap();
}
