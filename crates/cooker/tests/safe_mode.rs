use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use ck_server::Runtime;
use ck_server::management::api::{Management, Options};
use ck_server::store::{config_store::ConfigStore, credential_store::CredentialDb};
use tower::ServiceExt as _;

const TEMPLATE_KEY: &str = "your-api-key-2";
const PRIVATE_KEY: &str = "not-a-template";
const MANAGEMENT_KEY: &str = "dummy-safe-mode-management";

struct Server {
    app: axum::Router,
    runtime: Arc<Runtime>,
    management: Arc<Management>,
    assembly: cooker::Assembly,
    _dir: tempfile::TempDir,
}

impl Server {
    async fn start(startup_key: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ConfigStore::open(&dir.path().join("cooker.db")).unwrap());
        store
            .import_yaml(&config(startup_key), "test", "safe-mode startup")
            .unwrap();
        let db = CredentialDb::initialize(store.clone()).unwrap();
        let mut config = store.load().unwrap().config;
        config.auth_dir = db.auth_dir();
        let assembly = cooker::assemble(Arc::new(config), store.clone()).await.unwrap();
        let streams = ck_stream::Store::open(ck_stream::Config::new(dir.path().join("streams"))).unwrap();
        let runtime = Runtime::new(assembly.control.clone(), streams, Vec::new(), db).unwrap();
        let management = Management::with_options(
            runtime.clone(),
            store,
            Options {
                management_password: Some(MANAGEMENT_KEY.into()),
                log_dir: Some(dir.path().join("logs")),
                update_check_disabled: Some(true),
                ..Default::default()
            },
        );
        let app = cooker::app(&runtime, management.clone());
        Self {
            app,
            runtime,
            management,
            assembly,
            _dir: dir,
        }
    }

    fn reload(&self, key: &str) {
        self.management
            .config_store()
            .import_yaml(&config(key), "test", "safe-mode reload")
            .unwrap();
        assert!(self.runtime.config().client_keys.iter().any(|entry| entry.key == key));
    }

    async fn request(&self, method: Method, path: &str, key: &str, body: Body) -> Response {
        self.app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .extension(ConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 12345))))
                    .header(header::AUTHORIZATION, format!("Bearer {key}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(body)
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    async fn stop(self) {
        drop(self.app);
        self.management.shutdown().await;
        drop(self.management);
        self.runtime.begin_credential_shutdown();
        self.runtime.finish_shutdown().await.unwrap();
        self.assembly.shutdown().await.unwrap();
    }
}

fn config(key: &str) -> String {
    format!("access:\n  api-keys: [{key}, {PRIVATE_KEY}]\n")
}

#[tokio::test]
async fn template_key_startup_blocks_chat_before_inference() {
    let server = Server::start(TEMPLATE_KEY).await;
    let response = server
        .request(
            Method::POST,
            "/v1/chat/completions",
            TEMPLATE_KEY,
            // Invalid JSON cannot be dispatched even without the guard.
            Body::from("{"),
        )
        .await;
    let (parts, body) = response.into_parts();
    let body = to_bytes(body, 4096).await.unwrap();
    server.stop().await;
    assert_eq!(parts.status, StatusCode::FORBIDDEN, "{body:?}");
    assert_eq!(parts.headers["x-ck-safe-mode"], "example-api-key");
    assert_eq!(parts.headers[header::CONTENT_TYPE], "application/json; charset=utf-8");
    assert_eq!(parts.headers[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
    assert_eq!(
        body,
        r#"{"error":"unsafe_example_api_key","message":"Proxy API endpoints are disabled because api-keys contains template values. Open /management.html?safe-mode=configure, update api-keys in Management, then retry."}"#
    );
}

#[tokio::test]
async fn safe_mode_keeps_health_and_management_access_and_cors() {
    let server = Server::start(TEMPLATE_KEY).await;
    for (method, path, status) in [
        (Method::OPTIONS, "/v1/chat/completions", StatusCode::NO_CONTENT),
        (Method::GET, "/healthz", StatusCode::OK),
        (Method::HEAD, "/healthz", StatusCode::OK),
        (Method::GET, "/admin/v0/config/effective", StatusCode::OK),
        (Method::GET, "/management.html?safe-mode=configure", StatusCode::OK),
        (Method::GET, "/v11/models", StatusCode::NOT_FOUND),
    ] {
        let empty = method == Method::HEAD || method == Method::OPTIONS;
        let response = server.request(method, path, MANAGEMENT_KEY, Body::empty()).await;
        assert_eq!(response.status(), status, "{path}");
        assert_eq!(response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        assert!(!response.headers().contains_key("x-ck-safe-mode"), "{path}");
        if path == "/management.html?safe-mode=configure" {
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-cache");
        }
        if empty {
            assert!(to_bytes(response.into_body(), 4096).await.unwrap().is_empty(), "{path}");
        }
    }
    for (method, path) in [(Method::GET, "/"), (Method::HEAD, "/management.html")] {
        let head = method == Method::HEAD;
        let response = server.request(method, path, PRIVATE_KEY, Body::empty()).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(response.headers()[header::CONTENT_TYPE], "text/html; charset=utf-8");
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        if head {
            assert!(body.is_empty(), "{path}");
        } else {
            let text = std::str::from_utf8(&body).unwrap();
            assert!(text.contains(TEMPLATE_KEY));
            assert!(!text.contains(PRIVATE_KEY));
        }
    }
    server.stop().await;
}

/// The binary's own layering: once the last client key is gone, another web site's preflight is
/// refused before CORS answers it.
#[tokio::test]
async fn removing_the_last_client_key_refuses_other_web_sites() {
    let server = Server::start("replacement-key").await;
    let preflight = || {
        let request = Request::builder()
            .method(Method::OPTIONS)
            .uri("/v1/chat/completions")
            .header(header::HOST, "127.0.0.1:8317")
            .header(header::ORIGIN, "http://other.invalid");
        server.app.clone().oneshot(request.body(Body::empty()).unwrap())
    };
    let response = preflight().await.unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    server
        .management
        .config_store()
        .import_yaml("access: {api-keys: []}\n", "test", "remove the client keys")
        .unwrap();
    assert!(server.runtime.config().open_access());
    let response = preflight().await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(!response.headers().contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));
    server.stop().await;
}

#[tokio::test]
async fn safe_mode_follows_the_keys_of_a_running_server() {
    for startup in [TEMPLATE_KEY, "replacement-key"] {
        let server = Server::start(startup).await;
        for key in [TEMPLATE_KEY, "replacement-key", TEMPLATE_KEY] {
            server.reload(key);
            let response = server.request(Method::GET, "/v1/models", key, Body::empty()).await;
            let guarded = key == TEMPLATE_KEY;
            assert_eq!(response.headers().contains_key("x-ck-safe-mode"), guarded);
            let status = if guarded { StatusCode::FORBIDDEN } else { StatusCode::OK };
            assert_eq!(response.status(), status, "startup={startup}, reload={key}");
        }
        server.stop().await;
    }
}
