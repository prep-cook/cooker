use super::*;
use ck_data_control::KeyRecord;
#[cfg(debug_assertions)]
use std::time::Duration;

#[cfg(debug_assertions)]
mod debug_listener;

/// A private directory under `TMPDIR`, so the tests run on a real filesystem.
fn scratch() -> tempfile::TempDir {
    tempfile::Builder::new().prefix("cooker-assembly-").tempdir().unwrap()
}

const LIMITED: &str =
    "access:\n  api-keys:\n    - {key: demo-key, limit: {tokens: 100, reset: never}}\n    - {key: plain-key}\n";

/// The store at `db`, created with `text`, and its config.
fn stored(db: &Path, text: &str) -> (Arc<ConfigStore>, Arc<Config>) {
    let file = db.with_extension("yaml");
    std::fs::write(&file, text).unwrap();
    let (store, config) = load_config(db, &file, FirstImport::Required).unwrap();
    (store, Arc::new(config))
}

/// Uses `tokens` with the client key `id`.
fn spend(control: &DataControl, id: &str, tokens: u64) {
    let request = control.admit(KeyRecord::Key(id)).unwrap();
    let output = ck_data_control::DataRef {
        kind: ck_data_control::DataKind::Document,
        purpose: ck_data_control::Purpose::AttemptOutput,
        source: 1,
        after: 0,
        generation: 1,
    };
    let attempt = control.attempt(&request, 1, (), output);
    let usage = ck_quota::Usage {
        total: Some(tokens),
        ..Default::default()
    };
    drop(control.complete(attempt.completion, Some(usage)));
}

fn used(assembly: &Assembly, id: &str) -> Option<u64> {
    assembly.control.quota().standing(id).map(|standing| standing.used)
}

#[tokio::test]
async fn a_restart_keeps_what_a_key_used() {
    let root = scratch();
    let db = root.path().join("cooker.db");
    let (store, config) = stored(&db, LIMITED);
    let assembly = assemble(config, store).await.unwrap();
    spend(&assembly.control, "key-1", 100);
    spend(&assembly.control, "key-2", 5);
    assembly.shutdown().await.unwrap();
    // The database is free again, and the file is not read a second time.
    let (store, config) = stored(&db, "");
    let assembly = assemble(config, store).await.unwrap();
    assert_eq!((used(&assembly, "key-1"), used(&assembly, "key-2")), (Some(100), None));
    let refused = assembly.control.admit(KeyRecord::Key("key-1"));
    assert!(
        matches!(refused, Err(ck_data_control::Refused::Quota { .. })),
        "{refused:?}"
    );
    assembly.shutdown().await.unwrap();
}

/// At the assembly layer, shutdown waits for a save that is still blocked, and the database
/// holds the latest count once it returns.
#[cfg(debug_assertions)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_waits_for_the_running_save() {
    let root = scratch();
    let db = root.path().join("cooker.db");
    let gate = root.path().join("gate");
    std::fs::write(&gate, "").unwrap();
    let (store, config) = stored(&db, LIMITED);
    let assembly = assemble_gated(config, store, Some(gate.clone())).await.unwrap();
    spend(&assembly.control, "key-1", 7);
    let mut shutdown = tokio::spawn(assembly.shutdown());
    let early = tokio::time::timeout(Duration::from_millis(300), &mut shutdown)
        .await
        .is_ok();
    // Release the save before any assertion, so a failure never leaves it blocked.
    std::fs::remove_file(&gate).unwrap();
    assert!(!early, "shutdown finished while the save was held");
    tokio::time::timeout(Duration::from_secs(10), shutdown)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let (store, _) = stored(&db, "");
    assert_eq!(Store::load(&*store).unwrap()["key-1"].used, 7);
}

#[path = "../../ck-server/tests/support/stream_upstream.rs"]
mod stream_upstream;

mod disconnect_client;
use disconnect_client::{assert_stream_gone, open_stream, slow_reply};

/// Disconnect does not pin the reusable request ID. The committed transport remains
/// resumable until ck-stream expires it; then the entire exchange releases its frames.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_disconnect_releases_its_request_id_and_pool_expiry_reclaims_the_streams() {
    let upstream = stream_upstream::StreamUpstream::start([slow_reply()]).await;
    let text = format!(
        "access:\n  api-keys: [plain-key]\napi-keys:\n  openai-compatibility:\n    - {{name: mock, base-url: '{}/v1', keys: [{{api-key: sk-up}}], models: [{{name: up-model, alias: fast}}]}}\n",
        upstream.url()
    );
    let root = scratch();
    let file = root.path().join("config.yaml");
    std::fs::write(&file, &text).unwrap();
    let (store, mut config) = load_config(&root.path().join("cooker.db"), &file, FirstImport::Required).unwrap();
    let backend = CredentialDb::initialize(store.clone()).unwrap();
    config.auth_dir = backend.auth_dir();
    let credentials = ck_provider::credentials::from_config(&config);
    let assembly = assemble(Arc::new(config), store).await.unwrap();
    let stream_config = ck_stream::Config::new(root.path().join("pool"));
    let ttl = stream_config.cache_ttl;
    let clock = Arc::new(ck_stream::ManualClock::default());
    let streams = ck_stream::Store::with_clock(stream_config, clock.clone()).unwrap();
    let runtime = ck_server::Runtime::new(assembly.control.clone(), streams, credentials, backend).unwrap();
    let before = runtime.streams().stats().used_frames;
    assert_eq!(assembly.control.request_ids().live(), 0);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(axum::serve(listener, ck_server::router(runtime.clone())).into_future());

    let (client, seen) = open_stream(addr).await;
    assert_eq!(
        assembly.control.request_ids().live(),
        1,
        "the request holds its ID while streaming"
    );
    let head = String::from_utf8_lossy(&seen);
    let id = head
        .lines()
        .find_map(|line| line.strip_prefix("x-ck-stream-id: "))
        .unwrap();
    drop(client);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while assembly.control.request_ids().live() != 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "disconnect pinned the request ID"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        runtime.streams().stats().used_frames > before,
        "the exchange remains retained"
    );
    clock.advance(ttl + Duration::from_secs(1));
    runtime.streams().tick().unwrap();
    // The request precedes its dependent in the cache; it is eligible next pass.
    runtime.streams().tick().unwrap();
    assert_eq!(
        runtime.streams().stats().used_frames,
        before,
        "TTL releases the exchange"
    );

    assert_stream_gone(addr, id).await;
    server.abort();
    let _ = server.await;
    runtime.finish_shutdown().await.unwrap();
    assembly.shutdown().await.unwrap();
}

#[test]
fn optional_first_import_only_tolerates_a_missing_file() {
    let dir = std::env::temp_dir().join(format!(
        "cooker-cloud-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("cooker.db");
    let missing = dir.join("missing.yaml");
    let (store, cfg) = load_config(&db, &missing, FirstImport::Cloud).unwrap();
    assert_eq!(cfg.port, ck_config::DEFAULT_PORT);
    assert!(!store.is_empty().unwrap(), "even an empty initial import is durable");
    std::fs::write(&missing, "server:\n  port: 9000\n").unwrap();
    drop(store);
    assert_eq!(
        load_config(&db, &missing, FirstImport::Required).unwrap().1.port,
        ck_config::DEFAULT_PORT,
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
    assert!(load_config(&dir.join("directory.db"), &dir, FirstImport::Cloud).is_err());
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
    let dir = std::env::temp_dir().join(format!(
        "cooker-fresh-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let missing = dir.join("config.yaml");
    let required = dir.join("required.db");
    assert!(load_config(&required, &missing, FirstImport::Required).is_err());
    assert!(!required.exists(), "a failed required import creates no database");
    let db = dir.join("cooker.db");
    let (store, cfg) = load_config(&db, &missing, FirstImport::Defaults).unwrap();
    assert_eq!(cfg.listen_host(false), "127.0.0.1", "the defaults write no host");
    assert_eq!(cfg.port, ck_config::DEFAULT_PORT);
    assert!(!store.is_empty().unwrap(), "the defaults are the first revision");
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
    let dir = std::env::temp_dir().join(format!(
        "cooker-blank-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("config.yaml");
    for (i, blank) in ["", "  \n\t\n"].into_iter().enumerate() {
        std::fs::write(&file, blank).unwrap();
        let db = dir.join(format!("blank-{i}.db"));
        let (store, cfg) = load_config(&db, &file, FirstImport::Defaults).unwrap();
        assert_eq!(cfg.port, ck_config::DEFAULT_PORT, "blank file {i}");
        assert!(!store.is_empty().unwrap(), "the defaults are the first revision");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// A serving runtime scans its loaded OAuth credentials once: an expired Claude token
/// uses its configured loopback proxy without any request or management refresh.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serve_proactively_refreshes_a_due_oauth_credential() {
    let (proxy_addr, connects, proxy) = refresh_attempt_proxy().await;
    let root = scratch();
    let file = root.path().join("config.yaml");
    std::fs::write(&file, "server: {host: 127.0.0.1, port: 0}\n").unwrap();
    let (config_store, mut config) = load_config(&root.path().join("cooker.db"), &file, FirstImport::Required).unwrap();
    let backend = CredentialDb::initialize(config_store.clone()).unwrap();
    config.auth_dir = backend.auth_dir();
    let credential = backend.auth_dir().join("claude.json");
    let expired = "2020-01-01T00:00:00Z";
    backend
        .save(
            &credential,
            serde_json::json!({
                "type": "claude",
                "access_token": "sk-ant-oat-test-old",
                "refresh_token": "test-refresh-token",
                "expired": expired,
                "account_uuid": "fixture",
                "claude_device_ids": ["b".repeat(64)],
                "proxy_url": format!("http://{proxy_addr}"),
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
    let config = Arc::new(config);
    let (listening, bound) = tokio::sync::oneshot::channel();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server = tokio::spawn({
        let config = config.clone();
        async move {
            let assembly = assemble(config.clone(), config_store.clone()).await.unwrap();
            let served = serve(
                &config,
                &assembly,
                config_store,
                backend,
                ServeOptions {
                    management: Default::default(),
                    local_model: false,
                },
                async move {
                    let _ = stopped.await;
                },
                Some(listening),
            )
            .await;
            let writer = assembly.shutdown().await;
            served.and(writer.map_err(|error| anyhow::anyhow!("quota writer shutdown unsaved: {error:?}")))
        }
    });
    tokio::time::timeout(Duration::from_secs(5), bound)
        .await
        .expect("serve did not bind")
        .unwrap();
    tokio::time::timeout(Duration::from_secs(4), connects.notified())
        .await
        .expect("a due credential was not refreshed proactively");
    let _ = stop.send(());
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    proxy.abort();
}

async fn refresh_attempt_proxy() -> (
    std::net::SocketAddr,
    Arc<tokio::sync::Notify>,
    tokio::task::JoinHandle<()>,
) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let connects = Arc::new(tokio::sync::Notify::new());
    let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let proxy = tokio::spawn({
        let connects = connects.clone();
        async move {
            loop {
                let (mut socket, _) = proxy_listener.accept().await.unwrap();
                let connects = connects.clone();
                tokio::spawn(async move {
                    let mut request = [0; 8];
                    if socket.read_exact(&mut request).await.is_ok() && &request == b"CONNECT " {
                        connects.notify_one();
                    }
                    socket
                        .write_all(b"HTTP/1.1 503 unavailable\r\ncontent-length: 0\r\n\r\n")
                        .await
                        .unwrap();
                });
            }
        }
    });

    (proxy_addr, connects, proxy)
}

#[test]
fn an_existing_database_does_not_reread_the_import_file() {
    let dir = std::env::temp_dir().join(format!(
        "cooker-import-once-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("cooker.db");
    let file = dir.join("config.yaml");
    std::fs::write(&file, "server:\n  port: 9\n").unwrap();
    assert_eq!(load_config(&db, &file, FirstImport::Required).unwrap().1.port, 9);
    std::fs::write(&file, "server:\n  port: 10\n").unwrap();
    assert_eq!(load_config(&db, &file, FirstImport::Required).unwrap().1.port, 9);
    std::fs::remove_dir_all(dir).unwrap();
}

/// The count follows the key's id: a new value and a moved entry keep it, and a key that was
/// gone in between starts at zero.
#[tokio::test]
async fn an_import_keeps_the_count_of_a_key_until_the_key_is_gone() {
    let root = scratch();
    let (store, config) = stored(&root.path().join("cooker.db"), LIMITED);
    let backend = CredentialDb::initialize(store.clone()).unwrap();
    let assembly = assemble(config, store.clone()).await.unwrap();
    let streams = ck_stream::Store::open(ck_stream::Config::from_environment().unwrap()).unwrap();
    let runtime = ck_server::Runtime::new(assembly.control.clone(), streams, Vec::new(), backend).unwrap();
    spend(&assembly.control, "key-1", 60);
    let publish = |text: &str| {
        store.import_yaml(text, "test", "").unwrap();
        assert!(runtime.publish_config(store.load().unwrap().config));
        used(&assembly, "key-1")
    };
    let moved = "access:\n  api-keys:\n    - {key: new-key, limit: {tokens: 5, reset: never}}\n    - {key: demo-key, limit: {tokens: 100, reset: never}}\n";
    assert_eq!(publish(moved), Some(60), "moved behind a new key");
    let new_id = (runtime.config().client_keys.iter())
        .find_map(|key| (key.key == "new-key").then(|| key.id.clone()))
        .unwrap();
    assert_eq!(used(&assembly, &new_id), Some(0));
    assert_eq!(publish("access: {api-keys: [plain-key]}\n"), None);
    assert_eq!(publish(LIMITED), Some(0));
    runtime.finish_shutdown().await.unwrap();
    assembly.shutdown().await.unwrap();
    assert!(Store::load(&*store).unwrap().is_empty());
}
