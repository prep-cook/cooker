use std::time::Duration;

mod online_login;
mod shutdown;

use super::login::{BuiltinCommand, login_save, online_siwc_target, provider_login_result, selected_command};
use super::*;
use shutdown::shutdown_driver;

fn isolated_service_yaml(dir: &std::path::Path) -> String {
    "server:\n  host: 127.0.0.1\n  port: 0\n".to_owned() + &catalog_sources_test::embedded_catalog_sources(dir)
}

#[test]
fn bare_tui_address_prefers_the_published_database_over_yaml() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("cooker.db");
    let yaml = dir.path().join("config.yaml");
    let owner = ConfigStore::open(&db).unwrap();
    owner
        .import_yaml("management: {base-url: 'http://127.0.0.1:1234'}", "test", "owner")
        .unwrap();
    std::fs::write(&yaml, "server: {port: 4321}").unwrap();
    assert_eq!(
        tui_client_base_url(&db, &yaml, FirstImport::Defaults).unwrap(),
        "http://127.0.0.1:1234"
    );
    let missing = dir.path().join("absent.db");
    assert_eq!(
        tui_client_base_url(&missing, &yaml, FirstImport::Defaults).unwrap(),
        "http://127.0.0.1:4321"
    );
    std::fs::remove_file(yaml.clone()).unwrap();
    assert_eq!(
        tui_client_base_url(&missing, &yaml, FirstImport::Defaults).unwrap(),
        "http://127.0.0.1:8317"
    );
    assert!(!missing.exists());
}

#[test]
fn standalone_password_is_a_private_random_capability() {
    use base64::Engine as _;
    let generated = standalone_password(String::new()).unwrap();
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(&generated)
        .unwrap_or_default();
    assert_eq!(decoded.len(), 32, "standalone key must be a 256-bit capability");
    assert_ne!(generated, standalone_password(String::new()).unwrap());
    assert_eq!(
        standalone_password("explicit-fixture-key".into()).unwrap(),
        "explicit-fixture-key"
    );
}

#[tokio::test]
async fn provider_login_failures_do_not_echo_mock_exchange_body() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new().fallback(|| async {
        (
            axum::http::StatusCode::BAD_REQUEST,
            r#"{"error":"fake-oauth-token-canary"}"#,
        )
    });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let oauth = ck_provider::codex_oauth::CodexOAuth::with_endpoints(
        wreq::Client::builder().no_proxy().build().unwrap(),
        &base,
        &base,
        &base,
    );
    let outcome = oauth
        .exchange("fake-code", "http://127.0.0.1/callback", "fake-verifier")
        .await;
    let raw = outcome.as_ref().err().unwrap();
    assert_eq!(raw.status, 400);
    assert!(String::from_utf8_lossy(&raw.body).contains("fake-oauth-token-canary"));
    let failure = provider_login_result("Codex", outcome).err().unwrap();
    assert!(!format!("{failure:#}").contains("fake-oauth-token-canary"));
    assert!(!format!("{failure:?}").contains("fake-oauth-token-canary"));
    assert!(format!("{failure:#}").contains("400"));
    server.abort();
    let _ = server.await;
}

#[test]
fn command_line_definition_is_valid() {
    use clap::CommandFactory as _;
    Args::command().debug_assert();
    // A flag from the server/login command must not be silently ignored in a config command.
    assert!(parse_args(["cooker", "--vertex-import", "key.json", "config", "validate"]).is_err());
}

#[tokio::test]
async fn online_builtin_flows_wait_for_durable_save_and_preserve_source_fences() {
    online_login::run().await;
}

#[tokio::test]
async fn online_codex_and_claude_require_the_owner_proxy_settings() {
    use axum::{
        Json, Router,
        http::StatusCode,
        routing::{get, post},
    };
    let app = Router::new()
        .route(
            "/admin/v0/config/revisions",
            get(|| async { Json(serde_json::json!({"revisions": []})) }),
        )
        .route(
            "/admin/v0/config/apply",
            post(|| async { Json(serde_json::json!({"dry_run": true, "written": false})) }),
        )
        .route(
            "/admin/v0/config/resources/setting/requests",
            get(|| async { StatusCode::SERVICE_UNAVAILABLE }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let owner = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    for flag in ["--codex-login", "--codex-device-login", "--claude-login"] {
        let args = parse_args(["cooker", flag, "--management-base-url", &base, "--password", "fixture"]).unwrap();
        let error = super::login::online_command(&args).await.unwrap_err();
        assert_eq!(error.to_string(), "HTTP 503", "{flag}");
    }
    owner.abort();
}

#[test]
fn mixed_command_flags_use_the_same_priority_for_online_admission_and_execution() {
    for (flags, selected) in [
        (
            vec!["--vertex-import", "key.json", "--siwc-bind", "target.json"],
            BuiltinCommand::Vertex,
        ),
        (
            vec!["--codex-login", "--siwc-bind", "target.json"],
            BuiltinCommand::Siwc,
        ),
        (
            vec!["--codex-device-login", "--antigravity-login"],
            BuiltinCommand::Antigravity,
        ),
        (vec!["--codex-login", "--claude-login"], BuiltinCommand::Codex),
        (vec!["--claude-login", "--kimi-login"], BuiltinCommand::Claude),
    ] {
        let args = Args::try_parse_from(std::iter::once("cooker").chain(flags.iter().copied())).unwrap();
        assert_eq!(selected_command(&args), Some(selected), "{flags:?}");
    }
}

#[test]
fn online_siwc_destinations_keep_owner_identity_without_client_filesystem_access() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("owner-cache");
    assert!(!root.exists());
    let sources = tui::CredentialSources {
        auth_dir: root.clone(),
        documents: std::collections::BTreeMap::from([(
            "c.json".into(),
            tui::CredentialSource {
                bytes: Vec::new(),
                sha256: "00".repeat(32),
            },
        )]),
    };
    assert_eq!(online_siwc_target(" c.json ", &sources).unwrap(), "c.json");
    assert_eq!(
        online_siwc_target(root.join("c.json").to_str().unwrap(), &sources).unwrap(),
        "c.json"
    );
    for target in ["../c.json", "nested/c.json", "missing.json", "."] {
        assert!(online_siwc_target(target, &sources).is_err(), "{target}");
    }
    assert!(online_siwc_target(root.parent().unwrap().join("outside.json").to_str().unwrap(), &sources).is_err());
    assert!(
        !root.exists(),
        "resolving a remote destination must not create or inspect a client cache"
    );
}

#[test]
fn cli_changes_and_deletions_survive_reopen() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().to_path_buf();
    let path = root.join("cooker.db");
    let mut config = Config::parse("").unwrap();
    let db = initialize_credentials(Arc::new(ConfigStore::open(&path).unwrap()), &mut config).unwrap();
    assert_eq!(config.auth_dir, db.auth_dir());
    db.save(
        &config.auth_dir.join("claude-old.json"),
        b"{\"type\":\"claude\",\"old\":true}",
    )
    .unwrap();
    let canonical = config.auth_dir.join("claude-new.json");
    let bytes = b"{\"type\":\"claude\",\"access_token\":\"new\",\"unknown\":[1,2]}";
    let (save, failure) = login_save(db.clone());
    ck_provider::login_store::save_login(
        Some(&save),
        &[canonical.clone(), config.auth_dir.join("claude-old.json")],
        || {
            std::fs::write(&canonical, bytes).map_err(|error| error.to_string())?;
            std::fs::remove_file(config.auth_dir.join("claude-old.json")).map_err(|error| error.to_string())
        },
    )
    .unwrap();
    assert!(failure.lock().unwrap().is_none());
    drop(save);
    drop(db);
    std::fs::remove_dir_all(&config.auth_dir).unwrap();
    let db = CredentialDb::initialize(Arc::new(ConfigStore::open(&path).unwrap())).unwrap();
    assert_eq!(std::fs::read(&canonical).unwrap(), bytes);
    assert!(db.read(&config.auth_dir.join("claude-old.json")).unwrap().is_none());
    assert!(!config.auth_dir.join("claude-old.json").exists());
    drop(db);
}

#[test]
fn cli_durable_failure_is_returned_and_restores_working_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().to_path_buf();
    let path = root.join("cooker.db");
    let owner = Arc::new(ConfigStore::open(&path).unwrap());
    let db = CredentialDb::initialize(owner.clone()).unwrap();
    let auth = db.auth_dir().join("login.json");
    db.save(&auth, b"{\"old\":true}").unwrap();
    let (save, failure) = login_save(db.clone());
    let blocker = operator_test::block_checkpoint_install(&owner);
    let mut called = false;
    let result = ck_provider::login_store::save_login(Some(&save), std::slice::from_ref(&auth), || {
        called = true;
        std::fs::write(&auth, b"{\"new\":true}").map_err(|error| error.to_string())
    });
    drop(blocker);
    assert!(result.unwrap_err().contains("commit CLI credentials to SQLite"));
    assert!(failure.lock().unwrap().is_some());
    assert!(
        called,
        "a real writer mutation must be rolled back after failed checkpoint installation"
    );
    assert_eq!(std::fs::read(&auth).unwrap(), b"{\"old\":true}");
    assert_eq!(db.read(&auth).unwrap().unwrap(), b"{\"old\":true}");
    drop((save, db, owner));
}

#[test]
fn cli_writer_cannot_be_reverted_by_concurrent_materialization() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().to_path_buf();
    let path = root.join("cooker.db");
    let db = CredentialDb::initialize(Arc::new(ConfigStore::open(&path).unwrap())).unwrap();
    let auth = db.auth_dir().join("login.json");
    db.save(&auth, b"{\"old\":true}").unwrap();
    let watcher = db.clone();
    let (save, _) = login_save(db.clone());
    let (written, changed) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let target = auth.clone();
    let writer = std::thread::spawn(move || {
        ck_provider::login_store::save_login(Some(&save), std::slice::from_ref(&target), || {
            std::fs::write(&target, b"{\"new\":true}").map_err(|error| error.to_string())?;
            written.send(()).unwrap();
            released.recv().unwrap();
            Ok(())
        })
        .unwrap()
    });
    changed.recv().unwrap();
    let (started, starting) = std::sync::mpsc::channel();
    let (finished, done) = std::sync::mpsc::channel();
    let materializer = std::thread::spawn(move || {
        started.send(()).unwrap();
        watcher.materialize().unwrap();
        finished.send(()).unwrap();
    });
    starting.recv().unwrap();
    let blocked = done.recv_timeout(Duration::from_millis(100));
    release.send(()).unwrap();
    writer.join().unwrap();
    materializer.join().unwrap();
    assert!(matches!(blocked, Err(std::sync::mpsc::RecvTimeoutError::Timeout)));
    assert_eq!(db.read(&auth).unwrap().unwrap(), b"{\"new\":true}");
    assert_eq!(std::fs::read(&auth).unwrap(), b"{\"new\":true}");
    drop(db);
}

/// Positive configured worker counts override the CPU-based default.
#[test]
fn worker_threads_come_from_the_config() {
    let default = std::thread::available_parallelism().map_or(1, |n| n.get().min(2));
    let cfg = Config::parse("worker-threads: 5\n").unwrap();
    assert_eq!(worker_threads(Some(&cfg)), 5);
    for text in ["worker-threads: 0\n", "worker-threads: -3\n", ""] {
        let cfg = Config::parse(text).unwrap();
        assert_eq!(worker_threads(Some(&cfg)), default, "{text:?}");
    }
    assert_eq!(worker_threads(None), default);
}

#[test]
fn management_base_url_is_the_setting_else_the_local_port() {
    let url = |yaml: &str| management_base_url(&Config::parse(yaml).unwrap());
    assert_eq!(url("management: {base-url: ' http://y '}\n"), "http://y");
    assert_eq!(url("server: {port: 9}\n"), "http://127.0.0.1:9");
    assert_eq!(
        url("server: {port: 0}\nmanagement: {base-url: '  '}\n"),
        "http://127.0.0.1:8317"
    );
}

#[test]
fn standalone_url_follows_the_listener() {
    let url = |addr: &str, tls| standalone_base_url((addr.parse().unwrap(), tls));
    assert_eq!(url("127.0.0.1:4100", false).unwrap(), "http://127.0.0.1:4100");
    assert_eq!(url("0.0.0.0:4101", false).unwrap(), "http://127.0.0.1:4101");
    assert_eq!(url("[::]:4102", false).unwrap(), "http://[::1]:4102");
    assert_eq!(url("[::1]:4103", false).unwrap(), "http://[::1]:4103");
    assert!(url("192.0.2.7:4104", false).unwrap_err().contains("192.0.2.7"));
    assert!(url("127.0.0.1:4105", true).unwrap_err().contains("server.tls"));
}

/// `--tui --standalone` with no management key anywhere and `port: 0`: the TUI finds
/// the ephemeral port and signs in with the generated password.
#[tokio::test]
async fn service_shutdown_closes_keep_alive_and_settles_its_writer_before_cleanup() {
    shutdown_driver(false).await;
}

#[tokio::test]
async fn service_shutdown_reports_unpublished_checkpoint_and_resumes_it() {
    shutdown_driver(true).await;
}

#[tokio::test]
async fn standalone_server_starts_without_any_secret() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let store = Arc::new(ConfigStore::open(&dir.join("cooker.db")).unwrap());
    store
        .import_yaml(&isolated_service_yaml(dir), "test", "standalone server")
        .unwrap();
    let mut config = store.load().unwrap().config;
    let backend = initialize_credentials(store.clone(), &mut config).unwrap();
    assert!(config.management.secret_key.is_empty());
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let (listening, listener) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(serve(
        config,
        store,
        backend,
        cooker::ServeOptions {
            management: ck_server::management::api::Options {
                local_password: "fake-tui-password".into(),
                standalone: true,
                ..Default::default()
            },
            local_model: false,
        },
        async {
            let _ = stopped.await;
        },
        Some(listening),
    ));
    let base = standalone_base_url(listener.await.unwrap()).unwrap();
    assert_ne!(base, "http://127.0.0.1:0");
    assert!(tui::wait_ready(&base, "fake-tui-password").await);
    let _ = stop.send(());
    server.await.unwrap().unwrap();
}

/// Go `TestSIWCManagementRouteAccessControl`: the v8 SIWC bind route answers its
/// own validation once authorized, 401 without the key, and 403 naming
/// CK_MANAGEMENT_PASSWORD when no key exists (Go answers an empty 404; changed on
/// purpose, owner ruling 2026-11-13).
#[tokio::test]
async fn siwc_bind_route_follows_management_availability() {
    use tower::ServiceExt as _;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let store = Arc::new(ConfigStore::memory_with(""));
    let config = store.load().unwrap().config;
    for (name, enabled, authorized, want) in [
        ("authorized invalid target", true, true, 400),
        ("missing management key", true, false, 401),
        ("management disabled", false, true, 403),
    ] {
        let db_file = dir.join(format!("case-{want}.db"));
        let store = Arc::new(ConfigStore::open(&db_file).unwrap());
        let mut config = config.clone();
        let db = initialize_credentials(store.clone(), &mut config).unwrap();
        let (rt, assembly, _streams) = operator_test::runtime_with_db(config, Vec::new(), db).await;
        let options = ck_server::management::api::Options {
            // CK_MANAGEMENT_PASSWORD; with no config secret it alone decides availability.
            management_password: Some(if enabled {
                "fake-management-only".into()
            } else {
                String::new()
            }),
            // Keeps the log-folder probe out of the working directory.
            log_dir: Some(dir.join("logs")),
            ..Default::default()
        };
        let management = ck_server::management::api::Management::with_options(rt.clone(), store.clone(), options);
        let mut request = axum::http::Request::post("/admin/v0/sign-ins/siwc")
            .header("content-type", "application/json")
            .extension(axum::extract::ConnectInfo(SocketAddr::from((
                Ipv4Addr::LOCALHOST,
                1234,
            ))));
        if authorized {
            request = request.header("authorization", "Bearer fake-management-only");
        }
        let response = ck_server::http_service(&rt, management.clone())
            .oneshot(request.body(axum::body::Body::from("{}")).unwrap())
            .await
            .unwrap();
        let status = response.status().as_u16();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(status, want, "{name}: {}", String::from_utf8_lossy(&body));
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let (code, detail) = match want {
            400 => ("invalid_body", "invalid JSON request body"),
            401 => ("unauthorized", "missing management key"),
            _ => (
                "forbidden",
                "management key not set: start the server with CK_MANAGEMENT_PASSWORD",
            ),
        };
        assert_eq!(body["errors"][0]["code"], code, "{name}");
        assert_eq!(body["errors"][0]["detail"], detail, "{name}");
        management.shutdown().await;
        drop(management);
        rt.finish_shutdown().await.unwrap();
        assembly.shutdown().await.unwrap();
    }
}

#[test]
fn optional_first_import_only_tolerates_a_missing_file() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let db = dir.join("cooker.db");
    let missing = dir.join("missing.yaml");
    let (store, cfg) = load_config(&db, &missing, FirstImport::Cloud).unwrap();
    assert!(store.is_empty(), "nothing is committed while cloud waits");
    assert!(cloud_standby(&store, &cfg).is_some());
    std::fs::write(&missing, "server:\n  port: 9000\n").unwrap();
    drop(store);
    let (store, cfg) = load_config(&db, &missing, FirstImport::Cloud).unwrap();
    assert_eq!(cfg.port, 9000, "the restart imports the file that was added");
    assert_eq!(cloud_standby(&store, &cfg), None);
    drop(store);
    std::fs::write(&missing, "server:\n  port: 9001\n").unwrap();
    assert_eq!(
        load_config(&db, &missing, FirstImport::Cloud).unwrap().1.port,
        9000,
        "later starts do not read the file"
    );
    for (i, text) in ["server:\n  port: [\n", "server:\n  port: wrong\n", "- a\n- b\n"]
        .iter()
        .enumerate()
    {
        let broken = dir.join("broken.yaml");
        std::fs::write(&broken, text).unwrap();
        assert!(
            load_config(&dir.join(format!("invalid-{i}.db")), &broken, FirstImport::Cloud).is_err(),
            "{text}"
        );
    }
    assert!(load_config(&dir.join("directory.db"), dir, FirstImport::Cloud).is_err());
    let invalid_db = dir.join("invalid.db");
    std::fs::write(&invalid_db, "not SQLite").unwrap();
    assert!(
        load_config(&invalid_db, &missing, FirstImport::Cloud).is_err(),
        "a valid YAML file cannot mask a bad DB"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// A fresh volume: no database and no ./config.yaml start with defaults on port 8317;
/// an explicit `--config` that is missing still fails and creates no database.
#[test]
fn a_fresh_volume_starts_with_defaults_on_the_default_port() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let missing = dir.join("config.yaml");
    let required = dir.join("required.db");
    assert!(load_config(&required, &missing, FirstImport::Required).is_err());
    assert!(!required.exists(), "a failed required import creates no database");
    let db = dir.join("cooker.db");
    let (store, cfg) = load_config(&db, &missing, FirstImport::Defaults).unwrap();
    assert_eq!(cfg.port, ck_config::DEFAULT_PORT);
    assert!(!store.is_empty(), "the defaults are the first revision");
    drop(store);
    std::fs::write(&missing, "server:\n  port: 9\n").unwrap();
    assert_eq!(
        load_config(&db, &missing, FirstImport::Defaults).unwrap().1.port,
        ck_config::DEFAULT_PORT,
        "later starts do not read the file"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// A blank default `./config.yaml` (an empty or whitespace-only file) starts like a missing
/// one, on the default port.
#[test]
fn a_blank_default_config_starts_with_defaults_on_the_default_port() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let file = dir.join("config.yaml");
    for (i, blank) in ["", "  \n\t\n"].into_iter().enumerate() {
        std::fs::write(&file, blank).unwrap();
        let db = dir.join(format!("blank-{i}.db"));
        let (store, cfg) = load_config(&db, &file, FirstImport::Defaults).unwrap();
        assert_eq!(cfg.port, ck_config::DEFAULT_PORT, "blank file {i}");
        assert!(!store.is_empty(), "the defaults are the first revision");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// Cloud mode waits for a configuration: a blank file is none, though its port reads as the
/// default, and `port: 0` names no port to serve on.
#[test]
fn cloud_mode_serves_a_config_without_a_port() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let file = dir.join("config.yaml");
    let cases = [
        ("  \n\t\n", false),
        ("routing: {strategy: fill-first}\n", true),
        ("server: {port: 0}\n", false),
    ];
    for (i, (text, present)) in cases.into_iter().enumerate() {
        std::fs::write(&file, text).unwrap();
        let (store, cfg) = load_config(&dir.join(format!("cloud-{i}.db")), &file, FirstImport::Cloud).unwrap();
        assert_eq!(cloud_standby(&store, &cfg).is_none(), present, "{text:?}");
    }
}

#[test]
fn an_existing_database_does_not_reread_the_import_file() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let db = dir.join("cooker.db");
    let file = dir.join("config.yaml");
    std::fs::write(&file, "server:\n  port: 9\n").unwrap();
    assert_eq!(load_config(&db, &file, FirstImport::Required).unwrap().1.port, 9);
    std::fs::write(&file, "server:\n  port: 10\n").unwrap();
    assert_eq!(load_config(&db, &file, FirstImport::Required).unwrap().1.port, 9);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn explicit_host_listener_is_nonblocking_for_tokio() {
    let listener = bind("127.0.0.1", 0).unwrap();
    let port = listener.local_addr().unwrap().port();
    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
    let client = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port));
    let (client, accepted) = tokio::join!(client, listener.accept());
    assert!(client.is_ok() && accepted.is_ok());
}

#[test]
fn empty_host_is_dual_stack_and_port_in_use_is_an_error() {
    let listener = bind("", 0).unwrap();
    let port = listener.local_addr().unwrap().port();
    if listener.local_addr().unwrap().is_ipv6() {
        std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).expect("IPv4 reaches the [::] listener");
        std::net::TcpStream::connect((Ipv6Addr::LOCALHOST, port)).expect("IPv6 reaches the [::] listener");
    }
    let err = bind("", port).unwrap_err();
    assert_eq!(
        err.kind(),
        io::ErrorKind::AddrInUse,
        "must not silently fall back to IPv4"
    );
}
