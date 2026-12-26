use super::*;
use ck_server::store::config_store::ConfigStore;
use std::path::PathBuf;

async fn cli_one_worker(dir: PathBuf, args: Vec<String>) -> Output {
    tokio::task::spawn_blocking(move || {
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        cli_command(&dir, &args)
            .env("TOKIO_WORKER_THREADS", "1")
            .output()
            .unwrap()
    })
    .await
    .unwrap()
}

pub(super) struct OnlineOwner {
    pub(super) store: std::sync::Arc<ck_server::store::config_store::ConfigStore>,
    pub(super) runtime: std::sync::Arc<ck_server::Runtime>,
    management: std::sync::Arc<ck_server::management::api::Management>,
    assembly: cooker::Assembly,
    _streams: tempfile::TempDir,
    pub(super) base: String,
    server: tokio::task::JoinHandle<()>,
    batch_requests: std::sync::Arc<tokio::sync::Notify>,
}

pub(super) const MANAGEMENT_KEY: &str = "fake-config-cli-management-key";

impl OnlineOwner {
    pub(super) async fn start(dir: &Path, database: &Path) -> Self {
        let store = std::sync::Arc::new(ConfigStore::open(database).unwrap());
        let mut cfg = store.load().unwrap().config;
        let db = ck_server::store::credential_store::CredentialDb::initialize(store.clone()).unwrap();
        cfg.auth_dir = db.auth_dir();
        let (runtime, assembly, streams) = operator_test::runtime_with_db(cfg, Vec::new(), db).await;
        let management = ck_server::management::api::Management::with_options(
            runtime.clone(),
            store.clone(),
            ck_server::management::api::Options {
                management_password: Some(MANAGEMENT_KEY.into()),
                log_dir: Some(dir.join("logs")),
                update_check_disabled: Some(true),
                ..Default::default()
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let batch_requests = std::sync::Arc::new(tokio::sync::Notify::new());
        let observed = batch_requests.clone();
        let app = ck_server::management::api::router(management.clone()).layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let observed = observed.clone();
                async move {
                    if request.uri().path() == "/admin/v0/credential-sources/batch" {
                        observed.notify_one();
                    }
                    next.run(request).await
                }
            },
        ));
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });
        Self {
            store,
            runtime,
            management,
            assembly,
            _streams: streams,
            base,
            server,
            batch_requests,
        }
    }

    pub(super) async fn stop(self) {
        self.server.abort();
        let _ = self.server.await;
        self.management.shutdown().await;
        drop(self.management);
        self.runtime.finish_shutdown().await.unwrap();
        self.assembly.shutdown().await.unwrap();
    }
}

fn vertex_args(url: &str, password: &str) -> Vec<String> {
    [
        "--db",
        "local.db",
        "--config",
        "source.yaml",
        "--management-base-url",
        url,
        "--password",
        password,
        "--vertex-import",
        "account.json",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect::<Vec<_>>()
}

#[tokio::test]
async fn online_vertex_import_stages_privately_and_never_falls_back_on_one_worker() {
    let temp = scratch("online-vertex");
    let dir = temp.path().to_path_buf();
    std::fs::write(dir.join("source.yaml"), "server:\n  port: 0\n").unwrap();
    success(cli(&dir, &["--db", "service.db", "config", "import", "source.yaml"]));
    std::fs::copy(dir.join("service.db"), dir.join("local.db")).unwrap();
    let local_before = std::fs::read(dir.join("local.db")).unwrap();
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../ck-provider/tests/fixtures/vertex_go.json")).unwrap();
    let case = fixture["import"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["name"] == "basic")
        .unwrap();
    std::fs::write(dir.join("account.json"), case["input"].as_str().unwrap()).unwrap();
    let (name, expected) = case["files"].as_object().unwrap().iter().next().unwrap();
    let expected = expected.as_str().unwrap().as_bytes();
    let owner = OnlineOwner::start(&dir, &dir.join("service.db")).await;
    let output = success(cli_one_worker(dir.clone(), vertex_args(&owner.base, MANAGEMENT_KEY)).await);
    assert!(output.contains("Vertex credentials imported:"));
    assert!(!output.contains(MANAGEMENT_KEY));
    assert_eq!(
        std::fs::read(dir.join("local.db")).unwrap(),
        local_before,
        "an explicit online command must not initialize or write even a writable local database"
    );
    assert!(!dir.join("local.db.credentials").exists());
    let db = owner.runtime.store().credential_backend();
    let target = db.auth_dir().join(name);
    assert_eq!(db.read(&target).unwrap().unwrap(), expected);
    assert_eq!(std::fs::read(&target).unwrap(), expected);
    std::fs::write(dir.join("invalid.yaml"), "broken: [").unwrap();
    let mut same_owner = vertex_args(&owner.base, MANAGEMENT_KEY);
    same_owner[1] = "service.db".into();
    same_owner[3] = "invalid.yaml".into();
    success(cli_one_worker(dir.clone(), same_owner).await);
    assert_eq!(std::fs::read(dir.join("local.db")).unwrap(), local_before);
    assert_eq!(db.read(&target).unwrap().unwrap(), expected);

    assert_portable_vertex(&dir, &owner, name, expected);

    let (mut changed, committed) = import_vertex_while_lock_is_held(&dir, &owner, &db, &target, case, expected).await;
    reject_failed_vertex_imports(&dir, &owner, &target, &local_before, &committed, &mut changed).await;
    drop(db);
    owner.stop().await;
}

async fn reject_failed_vertex_imports(
    dir: &Path,
    owner: &OnlineOwner,
    target: &Path,
    local_before: &[u8],
    committed: &[u8],
    changed: &mut serde_json::Value,
) {
    changed["client_email"] = "must-not-save@fixture.invalid".into();
    std::fs::write(dir.join("account.json"), serde_json::to_vec(&changed).unwrap()).unwrap();
    let before = std::fs::read(owner.store.path().unwrap()).unwrap();
    let unused = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead = format!("http://{}", unused.local_addr().unwrap());
    drop(unused);
    let tls = owner.base.replacen("http://", "https://", 1);
    for (url, password) in [
        (owner.base.as_str(), "wrong-key"),
        (dead.as_str(), MANAGEMENT_KEY),
        (tls.as_str(), MANAGEMENT_KEY),
    ] {
        let output = cli_one_worker(dir.to_path_buf(), vertex_args(url, password)).await;
        assert!(!output.status.success());
        assert!(!String::from_utf8_lossy(&output.stdout).contains("Vertex credentials imported:"));
        assert!(!String::from_utf8_lossy(&output.stderr).contains(MANAGEMENT_KEY));
        assert_eq!(std::fs::read(dir.join("local.db")).unwrap(), local_before);
        assert_eq!(std::fs::read(owner.store.path().unwrap()).unwrap(), before);
        assert_eq!(std::fs::read(target).unwrap(), committed);
    }
    let blocked = operator_test::block_checkpoint_install(&owner.store);
    let output = cli_one_worker(dir.to_path_buf(), vertex_args(&owner.base, MANAGEMENT_KEY)).await;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("HTTP 500"));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("Vertex credentials imported:"));
    assert_eq!(std::fs::read(target).unwrap(), committed);
    assert_eq!(std::fs::read(dir.join("local.db")).unwrap(), local_before);
    assert_eq!(std::fs::read(owner.store.path().unwrap()).unwrap(), before);
    drop(blocked);
    success(cli_one_worker(dir.to_path_buf(), vertex_args(&owner.base, MANAGEMENT_KEY)).await);
    assert!(!dir.join("local.db.credentials").exists());
    assert!(
        !std::fs::read_dir(dir.join("tmp")).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("cooker-login-")
        }),
        "private client staging must be removed on success and failure"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn online_import_uses_the_owner_without_local_fallback() {
    let temp = scratch("online-owner");
    let dir = temp.path().to_path_buf();
    std::fs::write(dir.join("source.yaml"), config_source(8450)).unwrap();
    success(cli(&dir, &["--db", "service.db", "config", "import", "source.yaml"]));
    std::fs::copy(dir.join("service.db"), dir.join("local.db")).unwrap();
    let local_before = std::fs::read(dir.join("local.db")).unwrap();
    let owner = OnlineOwner::start(&dir, &dir.join("service.db")).await;
    let offline = cli(&dir, &["--db", "service.db", "config", "import", "source.yaml"]);
    assert!(
        !offline.status.success(),
        "offline writes cannot bypass an active owner"
    );
    assert!(String::from_utf8_lossy(&offline.stderr).contains("already owned"));
    std::fs::write(dir.join("source.yaml"), config_source(8451)).unwrap();
    let online = |url: &str, password: &str| {
        cli(
            &dir,
            &[
                "--db",
                "local.db",
                "--management-base-url",
                url,
                "--password",
                password,
                "config",
                "import",
                "source.yaml",
            ],
        )
    };
    let output = success(online(&owner.base, MANAGEMENT_KEY));
    assert!(!output.contains(MANAGEMENT_KEY));
    assert_eq!(owner.store.load().unwrap().config.port, 8451);
    assert_eq!(owner.runtime.config().port, 8451, "success follows runtime publication");
    assert_eq!(std::fs::read(dir.join("local.db")).unwrap(), local_before);
    assert!(output.contains("Restart the server"), "the port changed: {output}");
    std::fs::write(dir.join("source.yaml"), config_source(8450)).unwrap();
    let back = success(online(&owner.base, MANAGEMENT_KEY));
    assert!(!back.contains("Restart the server"), "the startup port is back: {back}");
    std::fs::write(dir.join("source.yaml"), config_source(8451)).unwrap();
    success(online(&owner.base, MANAGEMENT_KEY));

    import_with_environment_key(&dir, &owner, &local_before);
    std::fs::write(dir.join("source.yaml"), config_source(8451)).unwrap();
    success(online(&owner.base, MANAGEMENT_KEY));
    reject_failed_config_imports(&dir, &owner, &local_before, online);
    owner.stop().await;
}

fn reject_failed_config_imports(
    dir: &Path,
    owner: &OnlineOwner,
    local_before: &[u8],
    online: impl Fn(&str, &str) -> Output,
) {
    let remote_before = std::fs::read(dir.join("service.db")).unwrap();
    std::fs::write(dir.join("source.yaml"), config_source(8452)).unwrap();
    let unavailable = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_url = format!("http://{}", unavailable.local_addr().unwrap());
    drop(unavailable);
    let tls_url = owner.base.replacen("http://", "https://", 1);
    for (url, password) in [
        (owner.base.as_str(), "wrong-key"),
        (dead_url.as_str(), MANAGEMENT_KEY),
        (tls_url.as_str(), MANAGEMENT_KEY),
    ] {
        let output = online(url, password);
        assert!(
            !output.status.success(),
            "authentication/transport failure must be an error"
        );
        assert!(!String::from_utf8_lossy(&output.stderr).contains(MANAGEMENT_KEY));
        assert_eq!(std::fs::read(dir.join("local.db")).unwrap(), local_before);
        assert_eq!(std::fs::read(dir.join("service.db")).unwrap(), remote_before);
        assert_eq!(owner.runtime.config().port, 8451);
    }
    let blocked = operator_test::block_checkpoint_install(&owner.store);
    let output = online(&owner.base, MANAGEMENT_KEY);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("HTTP 500"));
    assert_eq!(std::fs::read(dir.join("local.db")).unwrap(), local_before);
    assert_eq!(std::fs::read(dir.join("service.db")).unwrap(), remote_before);
    assert_eq!(owner.runtime.config().port, 8451);
    drop(blocked);
    success(online(&owner.base, MANAGEMENT_KEY));
    assert_eq!(
        owner.runtime.config().port,
        8452,
        "the owner accepts work after storage is repaired"
    );
    assert_eq!(std::fs::read(dir.join("local.db")).unwrap(), local_before);
}

#[tokio::test]
async fn a_live_owner_allows_snapshot_reads_and_refuses_offline_logins() {
    let temp = scratch("owned-reads");
    let dir = temp.path().to_path_buf();
    let source = "server:\n  port: 8460\naccess:\n  api-keys: [fake-owned-client-secret]\n";
    std::fs::write(dir.join("source.yaml"), source).unwrap();
    success(cli(&dir, &["--db", "service.db", "config", "import", "source.yaml"]));
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../ck-provider/tests/fixtures/vertex_go.json")).unwrap();
    let case = fixture["import"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["name"] == "basic")
        .unwrap();
    std::fs::write(dir.join("account.json"), case["input"].as_str().unwrap()).unwrap();
    let (name, expected) = case["files"].as_object().unwrap().iter().next().unwrap();

    assert_silent_owner_excludes_writers(&dir);

    let owner = OnlineOwner::start(&dir, &dir.join("service.db")).await;
    let published = std::fs::read(dir.join("service.db")).unwrap();

    // Reading the published single-file snapshot is not a competing mutation.
    let redacted = success(cli(&dir, &["--db", "service.db", "config", "export"]));
    assert!(redacted.contains("8460"));
    assert!(!redacted.contains("fake-owned-client-secret"));
    let full = success(cli(&dir, &["--db", "service.db", "config", "export", "--secrets"]));
    assert!(full.contains("fake-owned-client-secret"));
    success(cli(&dir, &["--db", "service.db", "config", "validate"]));
    success(cli(&dir, &["--db", "service.db", "config", "validate", "source.yaml"]));
    success(cli(
        &dir,
        &["--db", "service.db", "config", "backup", "owned-backup.db"],
    ));
    assert_eq!(std::fs::read(dir.join("service.db")).unwrap(), published);

    // Offline writes, including a local login/import, still require ownership.
    let offline = cli(&dir, &["--db", "service.db", "--vertex-import", "account.json"]);
    assert!(
        !offline.status.success(),
        "an offline login cannot bypass the live owner"
    );
    assert!(String::from_utf8_lossy(&offline.stderr).contains("already owned"));
    let offline = cli(&dir, &["--db", "service.db", "config", "import", "source.yaml"]);
    assert!(!offline.status.success());
    assert_eq!(std::fs::read(dir.join("service.db")).unwrap(), published);
    let db = owner.runtime.store().credential_backend();
    assert!(db.read(&db.auth_dir().join(name)).unwrap().is_none());
    drop(db);
    owner.stop().await;

    // The backup taken under the live owner restores alone.
    assert_eq!(
        success(cli(&dir, &["--db", "owned-backup.db", "config", "export", "--secrets"])),
        full
    );
    // Once the owner has stopped, the same offline login acquires ownership.
    let output = success(cli(&dir, &["--db", "service.db", "--vertex-import", "account.json"]));
    assert!(output.contains("Vertex credentials imported:"));
    let store = std::sync::Arc::new(ConfigStore::open(&dir.join("service.db")).unwrap());
    let restored = ck_server::store::credential_store::CredentialDb::initialize(store.clone()).unwrap();
    assert_eq!(
        restored.read(&restored.auth_dir().join(name)).unwrap().unwrap(),
        expected.as_str().unwrap().as_bytes()
    );
    drop((restored, store));
}

#[tokio::test]
async fn busy_online_claude_callback_keeps_exit_13_and_removes_staging() {
    busy_online_callback(
        &["--claude-login"],
        "claude-fake.json",
        br#"{"type":"claude","access_token":"fake-busy-callback-token","email":"fake@example.invalid"}"#,
    )
    .await;
}

#[tokio::test]
async fn busy_online_siwc_callback_keeps_exit_13_and_removes_staging() {
    busy_online_callback(
        &["--siwc-bind", "codex-fake.json"],
        "codex-fake.json",
        br#"{"type":"codex","access_token":"fake-busy-callback-token","refresh_token":"fake-busy-refresh"}"#,
    )
    .await;
}

async fn busy_online_callback(provider_flags: &[&str], filename: &str, source: &[u8]) {
    let temp = scratch("busy-callback");
    let dir = temp.path();
    let database = dir.join("owner.db");
    let store = std::sync::Arc::new(ConfigStore::open(&database).unwrap());
    store.import_yaml("server: {port: 0}", "test", "busy callback").unwrap();
    let backend = ck_server::store::credential_store::CredentialDb::initialize(store.clone()).unwrap();
    backend.save(&backend.auth_dir().join(filename), source).unwrap();
    drop((store, backend));
    let owner = OnlineOwner::start(dir, &database).await;
    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = held.local_addr().unwrap().port().to_string();
    let args = [
        "--management-base-url",
        &owner.base,
        "--password",
        MANAGEMENT_KEY,
        "--oauth-callback-port",
        &port,
        "--no-browser",
    ]
    .into_iter()
    .chain(provider_flags.iter().copied())
    .map(str::to_owned)
    .collect();
    let output = cli_one_worker(dir.to_path_buf(), args).await;
    assert_eq!(
        output.status.code(),
        Some(13),
        "stdout: {:?}, stderr: {:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !dir.join("tmp").read_dir().unwrap().any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("cooker-login-")),
        "busy callback left credential staging behind"
    );
    owner.stop().await;
}

fn assert_portable_vertex(dir: &Path, owner: &OnlineOwner, name: &str, expected: &[u8]) {
    let copy = dir.join("portable.db");
    std::fs::copy(owner.store.path().unwrap(), &copy).unwrap();
    let cold = std::sync::Arc::new(ConfigStore::open(&copy).unwrap());
    let restored = ck_server::store::credential_store::CredentialDb::initialize(cold.clone()).unwrap();
    assert_eq!(
        restored.read(&restored.auth_dir().join(name)).unwrap().unwrap(),
        expected
    );
    drop((restored, cold));
}

async fn import_vertex_while_lock_is_held(
    dir: &Path,
    owner: &OnlineOwner,
    db: &ck_server::store::credential_store::CredentialDb,
    target: &Path,
    case: &serde_json::Value,
    expected: &[u8],
) -> (serde_json::Value, Vec<u8>) {
    owner.batch_requests.notified().await;
    let mut changed: serde_json::Value = serde_json::from_str(case["input"].as_str().unwrap()).unwrap();
    changed["private_key_id"] = "changed-key".into();
    std::fs::write(dir.join("account.json"), serde_json::to_vec(&changed).unwrap()).unwrap();
    let before = std::fs::read(owner.store.path().unwrap()).unwrap();
    let protocol_lock = ck_provider::codex_siwc_bind::lock_file(target).unwrap();
    let submitting = tokio::spawn(cli_one_worker(
        dir.to_path_buf(),
        vertex_args(&owner.base, MANAGEMENT_KEY),
    ));
    tokio::time::timeout(std::time::Duration::from_secs(15), owner.batch_requests.notified())
        .await
        .expect("the real CLI never submitted its rendered batch");
    assert_eq!(
        std::fs::read(target).unwrap(),
        expected,
        "the client must not modify server caches before its API command is admitted"
    );
    assert_eq!(std::fs::read(owner.store.path().unwrap()).unwrap(), before);
    let response = wreq::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .get(format!("{}/admin/v0/config/revisions?limit=1", owner.base))
        .bearer_auth(MANAGEMENT_KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        200,
        "a protocol-lock wait must leave the single async worker free"
    );
    drop(protocol_lock);
    success(submitting.await.unwrap());
    let committed = db.read(target).unwrap().unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&committed).unwrap()["service_account"]["private_key_id"],
        "changed-key"
    );

    (changed, committed)
}

fn config_source(port: u16) -> String {
    format!("server:\n  port: {port}\n")
}

fn import_with_environment_key(dir: &Path, owner: &OnlineOwner, local_before: &[u8]) {
    // The key can come from the environment instead of the command line; without
    // either, a non-interactive command sends none and the owner refuses it.
    let keyless = |key: Option<&str>| {
        let mut command = cli_command(
            dir,
            &[
                "--db",
                "local.db",
                "--management-base-url",
                &owner.base,
                "config",
                "import",
                "source.yaml",
            ],
        );
        match key {
            Some(key) => command.env("CK_MANAGEMENT_KEY", key),
            None => command.env_remove("CK_MANAGEMENT_KEY"),
        };
        command.stdin(std::process::Stdio::null()).output().unwrap()
    };
    std::fs::write(dir.join("source.yaml"), config_source(8453)).unwrap();
    let refused = keyless(None);
    assert!(!refused.status.success(), "no key must not authorize an online import");
    assert_eq!(owner.runtime.config().port, 8451);
    success(keyless(Some(MANAGEMENT_KEY)));
    assert_eq!(
        owner.runtime.config().port,
        8453,
        "the environment key authorizes the import"
    );
    assert_eq!(std::fs::read(dir.join("local.db")).unwrap(), local_before);
    // Ambient selectors (CK_DB, a config.yaml and .env in the working directory)
    // do not change what an online import computes or where it commits.
    std::fs::write(dir.join("config.yaml"), config_source(8499)).unwrap();
    std::fs::write(dir.join(".env"), "CK_DB=dotenv.db\n").unwrap();
    std::fs::write(dir.join("source.yaml"), config_source(8454)).unwrap();
    let ambient = cli_command(
        dir,
        &["--management-base-url", &owner.base, "config", "import", "source.yaml"],
    )
    .env("CK_DB", dir.join("ambient.db"))
    .env("CK_MANAGEMENT_KEY", MANAGEMENT_KEY)
    .stdin(std::process::Stdio::null())
    .output()
    .unwrap();
    success(ambient);
    assert_eq!(owner.runtime.config().port, 8454);
    assert!(!dir.join("ambient.db").exists() && !dir.join("dotenv.db").exists());
    std::fs::remove_file(dir.join(".env")).unwrap();
    std::fs::remove_file(dir.join("config.yaml")).unwrap();
}

fn assert_silent_owner_excludes_writers(dir: &Path) {
    // An owner without any reachable management API still excludes offline writers.
    let silent = ConfigStore::open(&dir.join("service.db")).unwrap();
    let unowned = std::fs::read(dir.join("service.db")).unwrap();
    for args in [
        vec!["--db", "service.db", "--vertex-import", "account.json"],
        vec!["--db", "service.db", "config", "import", "source.yaml"],
    ] {
        let offline = cli(dir, &args);
        assert!(
            !offline.status.success(),
            "{args:?} bypassed an owner whose API is unreachable"
        );
        assert!(String::from_utf8_lossy(&offline.stderr).contains("already owned"));
    }
    success(cli(dir, &["--db", "service.db", "config", "export"]));
    assert_eq!(std::fs::read(dir.join("service.db")).unwrap(), unowned);
    drop(silent);
}
