//! Source: 546ca49d ck-server/tests/{catalog_sources,model_updater}.rs. The process-wide
//! catalog stores are isolated from other test binaries; the service uses a real private DB.

use std::sync::Arc;
use std::time::Duration;

use ck_provider::registry::{self, codex_client_models, devin};
use ck_server::management::api::{Management, Options};
use ck_server::store::{config_store::ConfigStore, credential_store::CredentialDb};
use tokio::sync::Notify;
use tokio::time::timeout;
use tower::ServiceExt;

#[path = "support/catalog_sources.rs"]
mod catalog_sources_test;
#[allow(dead_code)]
#[path = "support/operator.rs"]
mod operator_test;

const DEADLINE: Duration = Duration::from_secs(5);
const FIRST: &str = "claude-r8-first";
const NEW: &str = "claude-r8-new";
const OLD: &str = "claude-r8-old";
const STOPPED: &str = "claude-r8-stopped";
const SUCCESSOR: &str = "claude-r8-successor";

// Each test publishes into the same catalog stores in this test binary.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
const DEVIN: &str = "devin/r8-file-catalog";
const CODEX_INSTRUCTIONS: &str = "R8 Codex file catalog instructions";

fn general(id: &str) -> String {
    let mut root: serde_json::Value = serde_json::from_str(registry::MODELS_JSON).unwrap();
    let mut model = root["claude"][0].clone();
    model["id"] = id.into();
    root["claude"].as_array_mut().unwrap().push(model);
    root.to_string()
}

#[derive(Default)]
struct Pending {
    seen: Notify,
    release: Notify,
    disconnected: Notify,
}

struct NotifyDrop(Arc<Pending>);

impl Drop for NotifyDrop {
    fn drop(&mut self) {
        self.0.disconnected.notify_one();
    }
}

fn held_source(pending: Arc<Pending>, id: &'static str) -> axum::Router {
    axum::Router::new().fallback(move || {
        let pending = pending.clone();
        async move {
            let _dropped = NotifyDrop(pending.clone());
            pending.seen.notify_one();
            pending.release.notified().await;
            general(id)
        }
    })
}

async fn mock_sources() -> (
    String,
    Arc<Pending>,
    Arc<Pending>,
    Arc<Notify>,
    tokio::task::JoinHandle<()>,
) {
    let old = Arc::new(Pending::default());
    let stopped = Arc::new(Pending::default());
    let invalid = Arc::new(Notify::new());
    let observed = invalid.clone();
    let app = axum::Router::new()
        .nest("/old", held_source(old.clone(), OLD))
        .nest("/stopped", held_source(stopped.clone(), STOPPED))
        .route(
            "/invalid",
            axum::routing::get(move || async move {
                observed.notify_one();
                r#"{"claude":[{"id":"claude-r8-invalid"},{"id":"claude-r8-invalid"}]}"#
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, old, stopped, invalid, task)
}

fn install_initial(store: &ConfigStore, root: &std::path::Path) {
    let sources = catalog_sources_test::embedded_catalog_sources(root);
    std::fs::write(root.join("catalog.json"), general(FIRST)).unwrap();
    let mut codex: serde_json::Value = serde_json::from_str(codex_client_models::CLIENT_MODELS_JSON).unwrap();
    let gpt = codex["models"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|m| m["slug"] == "gpt-5.5")
        .unwrap();
    gpt["base_instructions"] = CODEX_INSTRUCTIONS.into();
    std::fs::write(root.join("codex-catalog.json"), codex.to_string()).unwrap();
    std::fs::write(
        root.join("devin-catalog.json"),
        format!(r#"{{"devin":[{{"id":"{DEVIN}","display_name":"R8 Devin file catalog"}}]}}"#),
    )
    .unwrap();
    store
        .import_yaml(
            &(r#"api-keys:
  claude:
    - base-url: http://127.0.0.1:9
      keys: [{api-key: fake-upstream}]
  openai-compatibility:
    - name: mock
      base-url: http://127.0.0.1:9/v1
      keys: [{api-key: fake-upstream}]
      models: [{name: gpt-5.5}]
"#
            .to_owned()
                + &sources),
            "test",
            "initial catalog sources",
        )
        .unwrap();
}

fn set_source(store: &ConfigStore, source: &str) {
    store
        .edit("test", "change model catalog source", |doc| {
            doc["models"]["catalog"] = source.into();
            Ok(())
        })
        .unwrap();
}

async fn wait_for(check: impl Fn() -> bool) {
    timeout(DEADLINE, async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("configured catalog was not published");
}

async fn codex_models(app: axum::Router) -> serde_json::Value {
    let response = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/v1/models?client_version=0.130.0")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 8 << 20).await.unwrap()).unwrap()
}

async fn managed_runtime(
    root: &std::path::Path,
    source: Option<&str>,
) -> (
    Arc<ck_server::Runtime>,
    Arc<ConfigStore>,
    Arc<Management>,
    cooker::Assembly,
    tempfile::TempDir,
) {
    let store = Arc::new(ConfigStore::open(&root.join("cooker.db")).unwrap());
    install_initial(&store, root);
    if let Some(source) = source {
        set_source(&store, source);
    }
    let db = CredentialDb::initialize(store.clone()).unwrap();
    let mut config = store.load().unwrap().config;
    config.auth_dir = db.auth_dir();
    let credentials = ck_provider::credentials::from_config(&config);
    let (rt, assembly, _streams) = operator_test::runtime_with_db(config, credentials, db).await;
    let management = Management::with_options(
        rt.clone(),
        store.clone(),
        Options {
            update_check_disabled: Some(true),
            ..Default::default()
        },
    );
    (rt, store, management, assembly, _streams)
}

#[tokio::test]
async fn service_catalog_sources_publish_in_order_and_stop_at_shutdown() {
    let _serial = SERIAL.lock().await;
    let root = tempfile::tempdir().unwrap();
    let (rt, store, management, assembly, _streams) = managed_runtime(root.path(), None).await;
    let registered = |id| rt.registry().ids().any(|model| model == id);
    assert!(!registered(FIRST));
    rt.start_model_updater(false);
    wait_for(|| registered(FIRST)).await;
    wait_for(|| devin::lookup(DEVIN).is_some()).await;
    wait_for(|| String::from_utf8_lossy(&codex_client_models::snapshot().0).contains(CODEX_INSTRUCTIONS)).await;
    let catalog = codex_models(cooker::app(&rt, management.clone())).await;
    assert!(
        catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["base_instructions"] == CODEX_INSTRUCTIONS)
    );

    let (base, old, stopped, invalid, mock) = mock_sources().await;
    set_source(&store, &format!("{base}/invalid"));
    timeout(DEADLINE, invalid.notified()).await.unwrap();
    assert!(registered(FIRST));

    set_source(&store, &format!("{base}/old"));
    timeout(DEADLINE, old.seen.notified()).await.unwrap();
    let file = root.path().join("next-catalog.json");
    std::fs::write(&file, general(NEW)).unwrap();
    set_source(&store, file.to_str().unwrap());
    wait_for(|| registered(NEW)).await;
    timeout(DEADLINE, old.disconnected.notified())
        .await
        .expect("old request was not cancelled");
    old.release.notify_one();
    assert!(!registered(OLD));

    set_source(&store, &format!("{base}/stopped"));
    timeout(DEADLINE, stopped.seen.notified()).await.unwrap();
    rt.begin_shutdown();
    timeout(DEADLINE, stopped.disconnected.notified())
        .await
        .expect("shutdown did not cancel the catalog request");
    stopped.release.notify_one();
    // A commit while shutdown is draining cannot restart the updater.
    set_source(&store, &format!("{base}/old"));
    management.shutdown().await;
    timeout(DEADLINE, rt.clone().finish_shutdown()).await.unwrap().unwrap();
    assert!(!registered(STOPPED) && !registered(OLD) && registered(NEW));
    assert!(timeout(Duration::from_millis(100), old.seen.notified()).await.is_err());
    mock.abort();
    assembly.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn successor_runtime_replaces_held_catalog_read_and_survives_predecessor_shutdown() {
    let _serial = SERIAL.lock().await;
    let (base, old, late_a, _, mock) = mock_sources().await;
    let a_root = tempfile::tempdir().unwrap();
    let (a, a_store, a_management, a_assembly, _a_streams) =
        managed_runtime(a_root.path(), Some(&format!("{base}/old"))).await;
    a.start_model_updater(false);
    timeout(DEADLINE, old.seen.notified())
        .await
        .expect("A did not start its held read");

    let b_root = tempfile::tempdir().unwrap();
    let b_first = b_root.path().join("b-first.json");
    std::fs::write(&b_first, general(SUCCESSOR)).unwrap();
    #[cfg(target_os = "linux")]
    let b_first = {
        let link = b_root.path().join("b-link.json");
        std::os::unix::fs::symlink(b_first, &link).unwrap();
        link
    };
    let (b, b_store, b_management, b_assembly, _b_streams) = managed_runtime(b_root.path(), b_first.to_str()).await;
    b.start_model_updater(false);
    let registered = |id| b.registry().ids().any(|model| model == id);
    wait_for(|| registered(SUCCESSOR)).await;
    timeout(DEADLINE, old.disconnected.notified())
        .await
        .expect("B did not cancel A's read");
    old.release.notify_one();
    assert!(registered(SUCCESSOR) && !registered(OLD));

    // An old service cannot reacquire the catalog by committing different sources.
    set_source(&a_store, &format!("{base}/stopped"));
    assert!(
        timeout(Duration::from_millis(100), late_a.seen.notified())
            .await
            .is_err()
    );
    a_management.shutdown().await;
    timeout(DEADLINE, a.finish_shutdown()).await.unwrap().unwrap();
    a_assembly.shutdown().await.unwrap();

    let b_second = b_root.path().join("b-second.json");
    std::fs::write(&b_second, general("claude-r8-successor-reload")).unwrap();
    set_source(&b_store, b_second.to_str().unwrap());
    wait_for(|| registered("claude-r8-successor-reload")).await;
    assert!(!registered(OLD) && !registered(SUCCESSOR));
    b_management.shutdown().await;
    timeout(DEADLINE, b.finish_shutdown()).await.unwrap().unwrap();
    b_assembly.shutdown().await.unwrap();
    mock.abort();
}
