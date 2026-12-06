use super::*;
use ck_data_control::KeyRecord;
use ck_quota::Record;
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt as _;
#[cfg(debug_assertions)]
use std::time::Duration;

/// A private directory under `TMPDIR` (the plan's real-filesystem tests).
fn scratch() -> tempfile::TempDir {
    tempfile::Builder::new().prefix("cooker-assembly-").tempdir().unwrap()
}

fn config(data: &Path) -> Arc<Config> {
    let text = format!(
        "access:\n  api-keys: [legacy-key]\n  control-keys:\n    - {{ref: demo, key: demo-key}}\n    - {{ref: other, key: other-key}}\nquota: {{directory: {}}}\napi-keys:\n  openai-compatibility:\n    - {{name: mock, base-url: 'http://127.0.0.1:9/v1', keys: [{{api-key: sk-up}}], models: [{{name: up-model, alias: fast}}]}}\n",
        data.display()
    );
    Arc::new(Config::parse(&text).unwrap())
}

fn image(revision: u64, records: &[(&str, u64)]) -> Snapshot {
    Snapshot {
        format: ck_quota::FORMAT,
        revision,
        records: records
            .iter()
            .map(|&(name, remaining)| (name.to_owned(), Record { remaining }))
            .collect::<BTreeMap<_, _>>(),
    }
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn the_quota_file_round_trips_the_image_privately() {
    let root = scratch();
    let data = root.path().join("data");
    let file = QuotaFile::open(&data).unwrap();
    assert_eq!(file.path(), std::fs::canonicalize(&data).unwrap().join("quota.json"));
    assert_eq!(file.load().unwrap(), None);
    file.save(&image(3, &[("demo", 9)])).unwrap();
    assert_eq!(file.load().unwrap(), Some(image(3, &[("demo", 9)])));
    assert_eq!(
        std::fs::read_to_string(file.path()).unwrap(),
        r#"{"format":1,"revision":3,"records":{"demo":{"remaining":9}}}"#
    );
    assert_eq!((mode(&data), mode(file.path())), (0o700, 0o600));
    assert!(data.join("quota.json.lock").is_file());
}

#[test]
fn a_second_owner_is_refused_with_the_directory_named() {
    let root = scratch();
    let first = QuotaFile::open(root.path()).unwrap();
    let error = QuotaFile::open(root.path()).map(|_| ()).unwrap_err().to_string();
    assert!(error.contains("owned by another cooker process"), "{error}");
    assert!(error.contains(&root.path().display().to_string()), "{error}");
    drop(first);
    QuotaFile::open(root.path()).unwrap();
}

#[cfg(debug_assertions)]
#[test]
fn the_save_gate_holds_a_save_until_it_is_removed() {
    let root = scratch();
    let gate = root.path().join("gate");
    std::fs::write(&gate, "").unwrap();
    let file = QuotaFile::open(&root.path().join("data"))
        .unwrap()
        .with_save_gate(Some(gate.clone()));
    let (done, saved) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(|| done.send(file.save(&image(1, &[("demo", 1)]))).unwrap());
        assert!(
            saved.recv_timeout(Duration::from_millis(200)).is_err(),
            "saved through the gate"
        );
        assert_eq!(file.load().unwrap(), None);
        std::fs::remove_file(&gate).unwrap();
        saved.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
    });
    assert_eq!(file.load().unwrap(), Some(image(1, &[("demo", 1)])));
}

#[test]
fn init_creates_a_record_and_refuses_an_existing_one() {
    let root = scratch();
    let data = root.path().join("data");
    let config = config(&data);
    quota_init(&config, "demo", 100).unwrap();
    let error = quota_init(&config, "demo", 5).unwrap_err().to_string();
    assert!(error.contains("quota record demo already exists"), "{error}");
    assert!(error.contains("use quota top-up or quota reset"), "{error}");
    quota_init(&config, "other", 7).unwrap();
    let file = QuotaFile::open(&data).unwrap();
    assert_eq!(file.load().unwrap(), Some(image(2, &[("demo", 100), ("other", 7)])));
}

#[test]
fn init_refuses_a_ref_that_is_not_a_control_key() {
    let root = scratch();
    let data = root.path().join("data");
    let error = quota_init(&config(&data), "legacy-key", 5).unwrap_err().to_string();
    assert_eq!(error, "legacy-key is not a ref in access.control-keys");
    assert!(!data.exists(), "nothing was created");
}

#[tokio::test]
async fn assembly_restores_the_saved_balance() {
    let root = scratch();
    let data = root.path().join("data");
    let config = config(&data);
    quota_init(&config, "demo", 100).unwrap();
    let assembly = assemble(config).await.unwrap();
    let quota = assembly.control.quota();
    assert_eq!((quota.balance("demo"), quota.balance("other")), (Some(100), None));
    assert_eq!(quota.revisions(), ck_quota::Revisions { live: 1, saved: 1 });
    // The running service owns the directory: an offline init is refused.
    let error = quota_init(&assembly.control.config(), "other", 1)
        .unwrap_err()
        .to_string();
    assert!(error.contains("owned by another cooker process"), "{error}");
    assembly.shutdown().await.unwrap();
    quota_init(&self::config(&data), "other", 1).unwrap();
}

#[tokio::test]
async fn assembly_refuses_a_corrupt_quota_file() {
    let root = scratch();
    let data = root.path().join("data");
    QuotaFile::open(&data).unwrap();
    let path = data.join("quota.json");
    std::fs::write(&path, "{\"format\":1,").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let error = assemble(config(&data)).await.map(|_| ()).unwrap_err();
    assert!(format!("{error:#}").contains("load the quota file"), "{error:#}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"format\":1,");
}

#[tokio::test]
async fn assembly_without_a_quota_directory_has_no_quota() {
    let config = Config::parse(
        "access: {api-keys: [k]}\napi-keys: {openai-compatibility: [{base-url: http://u, keys: [{api-key: s}], models: [{name: m}]}]}\n")
    .unwrap();
    let assembly = assemble(Arc::new(config)).await.unwrap();
    assert!(assembly.control.admit(KeyRecord::Legacy).is_ok());
    assembly.shutdown().await.unwrap();
}

/// §5.5 item 12 at the assembly layer: shutdown waits for a save that is still blocked, and
/// the file holds the latest revision once it returns.
#[cfg(debug_assertions)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_waits_for_the_running_save() {
    let root = scratch();
    let data = root.path().join("data");
    let gate = root.path().join("gate");
    let config = config(&data);
    quota_init(&config, "demo", 100).unwrap();
    std::fs::write(&gate, "").unwrap();
    let assembly = assemble_gated(config, Some(gate.clone())).await.unwrap();
    let control = assembly.control.clone();
    let request = control.admit(KeyRecord::Control("demo")).unwrap();
    let output = ck_data_control::DataRef {
        kind: ck_data_control::DataKind::Document,
        purpose: ck_data_control::Purpose::AttemptOutput,
        source: 1,
        after: 0,
        generation: 1,
    };
    let attempt = control.attempt(&request, 1, (), output);
    drop(request);
    let usage = ck_quota::Usage {
        total: Some(7),
        input: None,
        output: None,
    };
    drop(control.complete(attempt.completion, Some(usage)));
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
    let file = QuotaFile::open(&data).unwrap();
    assert_eq!(file.load().unwrap(), Some(image(2, &[("demo", 93)])));
}

#[path = "../../ck-server/tests/support/stream_upstream.rs"]
mod stream_upstream;

/// Disconnect does not pin the reusable request ID. The committed transport remains
/// resumable until ck-stream expires it; then the entire exchange releases its frames.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_disconnect_releases_its_request_id_and_pool_expiry_reclaims_the_streams() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let mut events = String::new();
    for i in 0..40 {
        events.push_str(&format!(
            "data: {{\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"model\":\"up-model\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"x{i}\"}}}}]}}\n\n"
        ));
    }
    events.push_str("data: [DONE]\n\n");
    let upstream = stream_upstream::StreamUpstream::start([
        stream_upstream::Reply::sse(events).throttle(64, Duration::from_millis(40))
    ])
    .await;
    let text = format!(
        "access:\n  api-keys: [legacy-key]\napi-keys:\n  openai-compatibility:\n    - {{name: mock, base-url: '{}/v1', keys: [{{api-key: sk-up}}], models: [{{name: up-model, alias: fast}}]}}\n",
        upstream.url()
    );
    let root = scratch();
    let file = root.path().join("config.yaml");
    std::fs::write(&file, &text).unwrap();
    let (store, mut config) = load_config(&root.path().join("cooker.db"), &file, FirstImport::Required).unwrap();
    let backend = CredentialDb::initialize(store).unwrap();
    config.auth_dir = backend.auth_dir();
    let credentials = ck_provider::credentials::from_config(&config);
    let assembly = assemble(Arc::new(config)).await.unwrap();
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

    let body = r#"{"model":"fast","stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
    let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "POST /v1/chat/completions HTTP/1.1\r\nhost: x\r\nauthorization: Bearer legacy-key\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    );
    client.write_all(head.as_bytes()).await.unwrap();
    let mut seen = Vec::new();
    let mut buf = [0u8; 1024];
    while !seen.windows(5).any(|w| w == b"data:") {
        let n = tokio::time::timeout(Duration::from_secs(10), client.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(n > 0, "the response ended before its first event");
        seen.extend_from_slice(&buf[..n]);
    }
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

    let mut resume = tokio::net::TcpStream::connect(addr).await.unwrap();
    resume.write_all(format!(
        "GET /v1/streams?after=invalid HTTP/1.1\r\nhost: x\r\nauthorization: Bearer legacy-key\r\nx-ck-stream-id: {id}\r\nconnection: close\r\n\r\n",
    ).as_bytes()).await.unwrap();
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(5), resume.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert!(
        response.starts_with("HTTP/1.1 410 ") && response.contains("stream.gone"),
        "{response}"
    );
    server.abort();
    let _ = server.await;
    runtime.finish_shutdown().await.unwrap();
    assembly.shutdown().await.unwrap();
}

// Source: prep-cook/cooker 546ca49d crates/cooker/src/main.rs tests (`load_config`,
// :2661-2770). Changed: the cloud-mode readiness check (`cloud_config_present`) is not
// asserted; it moves with the CLI modes.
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
    assert_eq!(cfg.port, 0);
    assert!(!store.is_empty().unwrap(), "even an empty initial import is durable");
    std::fs::write(&missing, "server:\n  port: 9000\n").unwrap();
    drop(store);
    assert_eq!(load_config(&db, &missing, FirstImport::Required).unwrap().1.port, 0);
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
/// one, on the default port, instead of importing a config that listens on port 0.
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
            let assembly = assemble(config.clone()).await.unwrap();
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

/// L2f D2: a configuration publication and a restore of an earlier revision never touch
/// the quota image: `quota.json` keeps its bytes and the live balances stay.
#[tokio::test]
async fn a_config_restore_never_touches_the_quota_file() {
    let root = tempfile::Builder::new()
        .prefix("cooker-restore-")
        .tempdir_in("/var/tmp")
        .unwrap();
    let data = root.path().join("data");
    let file = root.path().join("config.yaml");
    let original = format!(
        "access:\n  control-keys:\n    - {{ref: demo, key: demo-key}}\nquota: {{directory: {}}}\napi-keys:\n  openai-compatibility:\n    - {{name: mock, base-url: 'http://127.0.0.1:9/v1', keys: [{{api-key: sk-up}}], models: [{{name: up-model}}]}}\n",
        data.display()
    );
    std::fs::write(&file, &original).unwrap();
    let db = root.path().join("cooker.db");
    let (store, mut config) = load_config(&db, &file, FirstImport::Required).unwrap();
    quota_init(&config, "demo", 100).unwrap();
    let quota_file = data.join("quota.json");
    let before = std::fs::read(&quota_file).unwrap();
    let backend = CredentialDb::initialize(store.clone()).unwrap();
    config.auth_dir = backend.auth_dir();
    let credentials = ck_provider::credentials::from_config(&config);
    let assembly = assemble(Arc::new(config)).await.unwrap();
    let streams = ck_stream::Store::open(ck_stream::Config::from_environment().unwrap()).unwrap();
    let runtime = ck_server::Runtime::new(assembly.control.clone(), streams, credentials, backend.clone()).unwrap();
    let revisions = assembly.control.quota().revisions();
    // An edit that drops the control key, then a restore of the original revision.
    let edited = original.replace(
        "    - {ref: demo, key: demo-key}\n",
        "    - {ref: other, key: other-key}\n",
    );
    for text in [edited.as_str(), original.as_str()] {
        store.import_yaml(text, "test", "restore").unwrap();
        let mut loaded = store.load().unwrap().config;
        loaded.auth_dir = backend.auth_dir();
        assert!(runtime.publish_config(loaded));
    }
    assert_eq!(runtime.config().access().control_keys[0].reference, "demo");
    assert_eq!(
        std::fs::read(&quota_file).unwrap(),
        before,
        "quota.json is byte-identical"
    );
    assert_eq!(assembly.control.quota().balance("demo"), Some(100));
    assert_eq!(assembly.control.quota().balance("other"), None);
    assert_eq!(assembly.control.quota().revisions(), revisions);
    runtime.finish_shutdown().await.unwrap();
    assembly.shutdown().await.unwrap();
    assert_eq!(std::fs::read(&quota_file).unwrap(), before);
}
