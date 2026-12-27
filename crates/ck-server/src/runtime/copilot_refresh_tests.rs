//! Renewing a Copilot token through the runtime: after a 401, before its expiry, and when
//! the GitHub token is refused.

use std::os::unix::fs::DirBuilderExt as _;
use std::path::PathBuf;
use std::sync::Arc;

use chrono::TimeDelta;
use ck_config::Config;
use ck_provider::copilot::CopilotExecutor;
use ck_provider::credential::Credential;
use serde_json::{Value, json};

use super::par_refresh_harness::{after_401, prepare};
use crate::Runtime;
use crate::store::credential_store::CredentialDb;

const ID: &str = "copilot-7.json";

/// A runtime holding one Copilot credential that expires in `expires_in`, whose token
/// exchange answers `status`.
async fn runtime(expires_in: TimeDelta, status: u16) -> (Arc<Runtime>, PathBuf) {
    let exchange = move || async move {
        let body = json!({"token": "fake-new-token", "expires_at": chrono::Utc::now().timestamp() + 1800});
        (axum::http::StatusCode::from_u16(status).unwrap(), axum::Json(body))
    };
    let app = axum::Router::new().route("/copilot_internal/v2/token", axum::routing::get(exchange));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let root = std::env::temp_dir().join(format!("cooker-copilot-refresh-{}", uuid::Uuid::new_v4()));
    std::fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    let database = Arc::new(crate::testing::config_store(&root.join("cooker.db")).unwrap());
    let backend = CredentialDb::initialize(database).unwrap();
    let document = json!({"type": "copilot", "access_token": "fake-old-token",
        "refresh_token": "fake-github-token",
        "expired": (chrono::Utc::now() + expires_in).to_rfc3339()});
    let path = backend.auth_dir().join(ID);
    backend.save(&path, document.to_string().as_bytes()).unwrap();
    let mut cfg = Config::parse("access:\n  api-keys: [client-key]\n").unwrap();
    cfg.auth_dir = backend.auth_dir();
    let scanned = backend.scan(&cfg).unwrap();
    let mut rt = crate::testing::runtime_new(cfg, scanned.credentials, backend);
    Arc::get_mut(&mut rt).unwrap().executors.devices.copilot = CopilotExecutor::default().with_oauth_host(&base);
    rt.store.note_loaded(&scanned.read);
    (rt, root)
}

fn current(rt: &Runtime) -> Arc<Credential> {
    rt.store.get(ID).unwrap()
}

fn access(credential: &Credential) -> Option<&str> {
    credential.metadata.get("access_token").and_then(Value::as_str)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_401_renews_the_token_before_it_is_due() {
    let (rt, root) = runtime(TimeDelta::hours(1), 200).await;
    let renewed = after_401(&rt, &current(&rt)).await.expect("a replacement");
    assert_eq!(access(&renewed), Some("fake-new-token"));
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_near_its_expiry_is_renewed() {
    let (rt, root) = runtime(TimeDelta::minutes(4), 200).await;
    let renewed = prepare(&rt, ID).await.unwrap();
    assert_eq!(access(&renewed), Some("fake-new-token"));
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_github_token_asks_for_a_new_sign_in() {
    for status in [401, 403] {
        let (rt, root) = runtime(TimeDelta::minutes(4), status).await;
        assert!(prepare(&rt, ID).await.is_err(), "{status}");
        let why = rt.store.rejection(&current(&rt));
        assert_eq!(why, Some("unauthorized (refresh token invalid)"), "{status}");
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_failure_keeps_the_token() {
    let (rt, root) = runtime(TimeDelta::minutes(4), 500).await;
    assert!(prepare(&rt, ID).await.is_err());
    assert_eq!(rt.store.rejection(&current(&rt)), None);
    assert_eq!(access(&current(&rt)), Some("fake-old-token"));
    assert!(rt.store.can_dispatch(&current(&rt)));
    std::fs::remove_dir_all(root).unwrap();
}
