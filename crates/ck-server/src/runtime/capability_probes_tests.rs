//! Which logins of the credential set are probed, and when their mark goes.

use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::Request;
use ck_provider::credential::Credential;
use ck_provider::registry::dynamic;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use crate::Runtime;
use crate::testing::mock::Mock;

/// The pinned catalog does not mark it as searching the web.
const MODEL: &str = "claude-sonnet-4-6";

/// A login on `mock`, as its file is read. The probe's marks are process-wide, so each has
/// a name of its own.
fn login(rt: &Runtime, base_url: &str) -> Credential {
    let config = rt.config();
    let path = config.auth_dir.join(format!("probe-{}.json", uuid::Uuid::new_v4()));
    let document = json!({"type": "antigravity", "access_token": "fake-access", "project_id": "p",
        "expired": "2099-01-01T00:00:00Z", "base_url": base_url});
    let bytes = document.to_string();
    let read = ck_provider::credentials::from_file(&config.auth_dir, &path, bytes.as_bytes());
    read.unwrap().unwrap()
}

/// Whether the registry serves web search for the login `id`.
fn serves_search(rt: &Runtime, id: &str) -> bool {
    let model = rt.registry().client_model(id, MODEL);
    model.is_some_and(|m| m.supports_web_search)
}

/// Whether `login`, enabled, would still register with web search.
fn marked(rt: &Runtime, login: &Credential) -> bool {
    let mut login = login.clone();
    login.disabled = false;
    let models = dynamic::models_for(&rt.config(), &Default::default(), &login, 0);
    models.iter().any(|m| m.id == MODEL && m.supports_web_search)
}

async fn until(done: impl Fn() -> bool) {
    for _ in 0..500 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the probe never landed");
}

#[tokio::test]
async fn logins_are_probed_at_start_and_once_enabled_and_lose_the_mark_when_removed() {
    let rt = crate::testing::runtime("").await;
    let (on, off) = (Mock::start(Vec::new()), Mock::start(Vec::new()));
    on.searchable(&[MODEL]);
    off.searchable(&[MODEL]);
    let kept = login(&rt, &on.base_url());
    let mut toggled = login(&rt, &off.base_url());
    toggled.disabled = true;
    rt.store().reconcile(vec![toggled.clone(), kept.clone()]);
    // Builds and caches the registry before any probe has answered.
    assert!(!serves_search(&rt, &kept.id));
    rt.start_capability_probes();
    until(|| serves_search(&rt, &kept.id)).await;
    assert!(off.probes().is_empty(), "a disabled login was probed");

    toggled.disabled = false;
    rt.store().reconcile(vec![toggled.clone(), kept.clone()]);
    until(|| serves_search(&rt, &toggled.id)).await;
    assert_eq!(off.probes().len(), 1);

    rt.store().reconcile(vec![kept.clone()]);
    until(|| !marked(&rt, &toggled)).await;
    assert!(marked(&rt, &kept));
    tokio::time::timeout(Duration::from_secs(10), rt.finish_shutdown())
        .await
        .expect("the watcher ends with the runtime")
        .unwrap();
}

#[tokio::test]
async fn antigravity_refreshes_without_a_store_or_config_change() {
    let rt = crate::testing::runtime("").await;
    let up = Mock::start(Vec::new());
    up.searchable(&[MODEL]);
    let account = login(&rt, &up.base_url());
    let id = account.id.clone();
    rt.store().reconcile(vec![account]);
    rt.start_capability_probes();
    until(|| serves_search(&rt, &id)).await;

    const NEXT: &str = "gemini-3.8-flash-tiered";
    assert!(!rt.registry().client_supports(&id, NEXT));
    up.searchable(&[NEXT]);
    tokio::time::pause();
    let margin = Duration::from_secs(60);
    tokio::time::advance(super::REFRESH_INTERVAL - margin).await;
    tokio::task::yield_now().await;
    assert_eq!(up.probes().len(), 1);
    tokio::time::advance(margin).await;
    tokio::time::resume();
    until(|| rt.registry().client_supports(&id, NEXT)).await;
    assert_eq!(up.probes().len(), 2);
    assert!(!rt.registry().client_supports(&id, MODEL));
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn antigravity_discovery_changes_client_lists_and_routing() {
    const ALLOWED: &str = "gemini-3.8-flash-tiered";
    let _catalogs = crate::testing::CATALOGS.lock().await;
    let upstream = axum::Router::new()
        .route("/v1internal:fetchAvailableModels", axum::routing::post(|| async {
            axum::Json(json!({"models": {ALLOWED: {}, MODEL: {"disabled": true}}}))
        }))
        .route("/v1internal:generateContent", axum::routing::post(|axum::Json(body): axum::Json<Value>| async move {
            assert_eq!(body["model"], ALLOWED);
            axum::Json(json!({"response": {"candidates": [{"content": {"role": "model", "parts": [{"text": "ok"}]}, "finishReason": "STOP"}]}}))
        }));
    let listen = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listen.local_addr().unwrap());
    let mock = tokio::spawn(async move { axum::serve(listen, upstream).await.unwrap() });
    let rt = crate::testing::runtime("").await;
    let account = login(&rt, &base);
    let id = account.id.clone();
    rt.store().reconcile(vec![account]);
    assert!(rt.registry().client_supports(&id, MODEL));
    rt.start_capability_probes();
    until(|| !rt.registry().client_supports(&id, MODEL)).await;

    let app = crate::routes::router(rt.clone());
    let call = |request: Request<Body>| {
        let app = app.clone();
        async move {
            let reply = app.oneshot(request).await.unwrap();
            let status = reply.status().as_u16();
            let body = to_bytes(reply.into_body(), 1 << 20).await.unwrap();
            (status, serde_json::from_slice::<Value>(&body).unwrap())
        }
    };
    for path in ["/v1/models", "/v1beta/models"] {
        let (status, body) = call(Request::get(path).body(Body::empty()).unwrap()).await;
        assert_eq!(status, 200, "{body}");
        let (entries, field, name) = if path == "/v1/models" {
            (&body["data"], "id", ALLOWED.to_owned())
        } else {
            (&body["models"], "name", format!("models/{ALLOWED}"))
        };
        assert_eq!(entries.as_array().unwrap().len(), 1, "{body}");
        assert_eq!(entries[0][field], name);
    }
    for model in [ALLOWED, MODEL] {
        let body = json!({"model": model, "messages": [{"role": "user", "content": "hello"}]}).to_string();
        let request = Request::post("/v1/chat/completions")
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let (status, body) = call(request).await;
        if model == ALLOWED {
            assert_eq!(status, 200, "{body}");
            assert_eq!(body["choices"][0]["message"]["content"], "ok");
        } else {
            assert_eq!(status, 404, "{body}");
            assert_eq!(body["error"]["code"], "model_not_found");
            assert_eq!(body["error"]["message"], format!("unknown provider for model {model}"));
        }
    }
    rt.finish_shutdown().await.unwrap();
    mock.abort();
}
