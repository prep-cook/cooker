//! Through the router: a provider key group of any family is switched off, and a key that the
//! server holds back after a refusal says so until it is reset.
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, Method, Request, StatusCode, Uri, header};
use axum::response::IntoResponse as _;
use ck_server::Runtime;
use ck_server::management::api::{Management, Options};
use ck_server::store::{config_store::ConfigStore, credential_store::CredentialDb};
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tower::ServiceExt as _;

const CLIENT: &str = "fake-client";
const MANAGER: &str = "fake-manager";

/// A Gemini upstream: it refuses `fake-limited` for its quota and answers `fake-held` only
/// when released.
struct Upstream {
    hits: AtomicUsize,
    arrived: Semaphore,
    release: Semaphore,
}

async fn upstream(State(state): State<Arc<Upstream>>, uri: Uri, headers: HeaderMap) -> axum::response::Response {
    state.hits.fetch_add(1, Ordering::SeqCst);
    let key = (headers
        .get("x-goog-api-key")
        .or_else(|| headers.get(header::AUTHORIZATION)))
    .and_then(|v| v.to_str().ok());
    if key.is_some_and(|key| key.ends_with("fake-limited")) && !uri.path().contains("sibling") {
        let error = json!({"error": {"code": 429, "message": "quota", "status": "RESOURCE_EXHAUSTED"}});
        return (StatusCode::TOO_MANY_REQUESTS, axum::Json(error)).into_response();
    }
    state.arrived.add_permits(1);
    state.release.acquire().await.unwrap().forget();
    let answer = json!({"candidates": [{"content": {"parts": [{"text": "finished"}], "role": "model"},
        "finishReason": "STOP"}]});
    if uri.path().ends_with(":streamGenerateContent") {
        let event = format!("data: {answer}\n\n");
        return ([(header::CONTENT_TYPE, "text/event-stream")], event).into_response();
    }
    axum::Json(answer).into_response()
}

struct Server {
    app: axum::Router,
    runtime: Arc<Runtime>,
    management: Arc<Management>,
    assembly: cooker::Assembly,
    upstream: Arc<Upstream>,
    _dir: tempfile::TempDir,
}

impl Server {
    async fn start() -> Self {
        Self::start_with("gemini", [("held", "fake-held"), ("limited", "fake-limited")]).await
    }

    /// A server with two key groups of `family`, each a name and a key.
    async fn start_with(family: &str, groups: [(&str, &str); 2]) -> Self {
        let upstream_state = Arc::new(Upstream {
            hits: AtomicUsize::new(0),
            arrived: Semaphore::new(0),
            release: Semaphore::new(0),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let routes = axum::Router::new()
            .fallback(upstream)
            .with_state(upstream_state.clone());
        tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let group = |name: &str, key: &str| {
            let sibling = if name == "limited" {
                ", {name: up-sibling, alias: sibling}"
            } else {
                ""
            };
            format!(
                "    - name: {name}\n      base-url: {base}\n      keys: [{{api-key: {key}}}]\n      \
                 models: [{{name: up-{name}, alias: {name}-model}}{sibling}]\n"
            )
        };
        let [first, second] = groups.map(|(name, key)| group(name, key));
        let config = format!("access: {{api-keys: [{CLIENT}]}}\napi-keys:\n  {family}:\n{first}{second}");
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ConfigStore::open(&dir.path().join("cooker.db")).unwrap());
        store.import_yaml(&config, "test", "startup").unwrap();
        let db = CredentialDb::initialize(store.clone()).unwrap();
        let mut config = store.load().unwrap().config;
        config.auth_dir = db.auth_dir();
        let credentials = ck_provider::credentials::from_config(&config);
        let assembly = cooker::assemble(Arc::new(config), store.clone()).await.unwrap();
        let streams = ck_stream::Store::open(ck_stream::Config::new(dir.path().join("streams"))).unwrap();
        let runtime = Runtime::new(assembly.control.clone(), streams, credentials, db).unwrap();
        ck_server::install_registry(&runtime);
        let options = Options {
            management_password: Some(MANAGER.into()),
            log_dir: Some(dir.path().join("logs")),
            update_check_disabled: Some(true),
            ..Default::default()
        };
        let management = Management::with_options(runtime.clone(), store, options);
        Self {
            app: ck_server::http_service(&runtime, management.clone()),
            runtime,
            management,
            assembly,
            upstream: upstream_state,
            _dir: dir,
        }
    }

    async fn stop(self) {
        drop(self.app);
        self.management.shutdown().await;
        drop(self.management);
        self.runtime.begin_credential_shutdown();
        self.runtime.finish_shutdown().await.unwrap();
        self.assembly.shutdown().await.unwrap();
    }

    fn request(&self, method: Method, path: &str, body: Option<Value>, if_match: Option<&str>) -> Request<Body> {
        let key = if path.starts_with("/admin/") { MANAGER } else { CLIENT };
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .extension(ConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 12345))))
            .header(header::AUTHORIZATION, format!("Bearer {key}"))
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(revision) = if_match {
            request = request.header(header::IF_MATCH, revision);
        }
        let body = body.map_or_else(Body::empty, |body| Body::from(body.to_string()));
        request.body(body).unwrap()
    }

    /// The status, the `ETag` and the body of one request.
    async fn send(&self, request: Request<Body>) -> (StatusCode, String, String) {
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let tag = response.headers().get(header::ETAG);
        let tag = tag.map(|tag| tag.to_str().unwrap().to_owned()).unwrap_or_default();
        let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (status, tag, String::from_utf8_lossy(&body).into_owned())
    }

    async fn get(&self, path: &str) -> (String, Value) {
        let (status, tag, body) = self.send(self.request(Method::GET, path, None, None)).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        (tag, serde_json::from_str(&body).unwrap())
    }

    async fn models(&self) -> Vec<String> {
        let (_, body) = self.get("/v1/models").await;
        let list = body["data"].as_array().unwrap().iter();
        let mut ids: Vec<String> = list.map(|model| model["id"].as_str().unwrap().to_owned()).collect();
        ids.sort();
        ids
    }

    fn chat(&self, model: &str) -> Request<Body> {
        let body = json!({"model": model, "messages": [{"role": "user", "content": "hi"}]});
        self.request(Method::POST, "/v1/chat/completions", Some(body), None)
    }
}

#[tokio::test]
async fn a_switched_off_group_leaves_routing_and_the_model_list_and_finishes_its_requests() {
    let server = Arc::new(Server::start().await);
    assert_eq!(server.models().await, ["held-model", "limited-model", "sibling"]);
    let running = {
        let (server, request) = (server.clone(), server.chat("held-model"));
        tokio::spawn(async move { server.send(request).await })
    };
    server.upstream.arrived.acquire().await.unwrap().forget();

    let (_, list) = server.get("/admin/v0/config/resources/provider").await;
    let resources = list["resources"].as_array().unwrap();
    let group = resources.iter().find(|r| r["spec"]["name"] == "held").unwrap();
    let path = format!("/admin/v0/config/resources/provider/{}", group["id"].as_str().unwrap());
    let (revision, _) = server.get(&path).await;
    let patch = server.request(Method::PATCH, &path, Some(json!({"disabled": true})), Some(&revision));
    let (status, _, body) = server.send(patch).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(server.get(&path).await.1["spec"]["disabled"], true);
    assert_eq!(server.models().await, ["limited-model", "sibling"]);
    let (status, _, body) = server.send(server.chat("held-model")).await;
    assert!(status.is_client_error() || status.is_server_error(), "{status}: {body}");
    assert_eq!(server.upstream.hits.load(Ordering::SeqCst), 1, "{body}");

    server.upstream.release.add_permits(1);
    let (status, _, body) = running.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("finished"), "{body}");
    Arc::into_inner(server).unwrap().stop().await;
}

#[tokio::test]
async fn a_key_held_back_says_why_and_until_when_and_can_be_reset() {
    let server = Server::start().await;
    let held_back = |usage: &Value| -> Vec<Value> {
        let keys = usage["upstream_keys"].as_array().unwrap();
        assert_eq!(keys.len(), 2, "{usage}");
        let cooling = keys
            .iter()
            .filter(|key| !key["cooldowns"].as_array().unwrap().is_empty());
        cooling.cloned().collect()
    };
    let usage = "/admin/v0/usage/upstream-keys";
    assert_eq!(held_back(&server.get(usage).await.1), Vec::<Value>::new());
    let (status, _, body) = server.send(server.chat("limited-model")).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");

    let (_, report) = server.get(usage).await;
    assert!(!report.to_string().contains("fake-limited"), "{report}");
    let keys = held_back(&report);
    assert_eq!(keys.len(), 1, "{report}");
    let cooldown = &keys[0]["cooldowns"][0];
    assert_eq!(cooldown["reason"], "quota", "{report}");
    assert!(cooldown["remaining_seconds"].as_u64().unwrap() > 0, "{report}");
    assert!(cooldown["retry_at"].is_string(), "{report}");

    server.upstream.release.add_permits(1);
    let (status, _, body) = server.send(server.chat("sibling")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let reset = reset_path(&keys[0]);
    let (status, _, body) = server.send(server.request(Method::POST, &reset, None, None)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_ne!(
        serde_json::from_str::<Value>(&body).unwrap()["models"],
        json!([]),
        "{body}"
    );
    assert_eq!(held_back(&server.get(usage).await.1), Vec::<Value>::new());
    let before = server.upstream.hits.load(Ordering::SeqCst);
    server.send(server.chat("limited-model")).await;
    assert_eq!(server.upstream.hits.load(Ordering::SeqCst), before + 1);
    server.stop().await;
}

fn reset_path(key: &Value) -> String {
    let part = |field: &str| key[field].as_str().unwrap().to_owned();
    let (provider, index) = (part("provider"), part("auth_index"));
    format!("/admin/v0/usage/upstream-keys/{provider}/{index}/cooldown/reset")
}

#[tokio::test]
async fn a_reset_leaves_the_other_provider_with_the_same_key_cooling() {
    let groups = [("east", "fake-limited"), ("west", "fake-limited")];
    let server = Server::start_with("openai-compatibility", groups).await;
    for model in ["east-model", "west-model"] {
        let (status, _, body) = server.send(server.chat(model)).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    }
    let cooling = |usage: &Value| -> Vec<String> {
        let keys = usage["upstream_keys"].as_array().unwrap().iter();
        let keys = keys.filter(|key| !key["cooldowns"].as_array().unwrap().is_empty());
        keys.map(|key| key["provider"].as_str().unwrap().to_owned()).collect()
    };
    let usage = "/admin/v0/usage/upstream-keys";
    let (_, report) = server.get(usage).await;
    assert_eq!(cooling(&report), ["east", "west"], "{report}");
    let east = &report["upstream_keys"][0];
    assert_eq!(east["auth_index"], report["upstream_keys"][1]["auth_index"], "{report}");

    let reset = server.request(Method::POST, &reset_path(east), None, None);
    let (status, _, body) = server.send(reset).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, report) = server.get(usage).await;
    assert_eq!(cooling(&report), ["west"], "{report}");
    server.stop().await;
}
