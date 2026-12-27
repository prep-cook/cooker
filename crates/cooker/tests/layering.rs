//! The layers the binary puts around the served routes.
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use ck_server::Runtime;
use ck_server::management::api::{Management, Options};
use ck_server::store::{config_store::ConfigStore, credential_store::CredentialDb};
use tower::ServiceExt as _;

struct Server {
    app: axum::Router,
    runtime: Arc<Runtime>,
    management: Arc<Management>,
    assembly: cooker::Assembly,
    _dir: tempfile::TempDir,
}

impl Server {
    async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ConfigStore::open(&dir.path().join("cooker.db")).unwrap());
        store
            .import_yaml("access: {api-keys: [fake-client-key]}\n", "test", "startup")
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
                management_password: Some("fake-management-key".into()),
                log_dir: Some(dir.path().join("logs")),
                update_check_disabled: Some(true),
                ..Default::default()
            },
        );
        let app = ck_server::http_service(&runtime, management.clone());
        Self {
            app,
            runtime,
            management,
            assembly,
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
}

/// The binary's own layering: once the last client key is gone, another web site's preflight is
/// refused before CORS answers it.
#[tokio::test]
async fn removing_the_last_client_key_refuses_other_web_sites() {
    let server = Server::start().await;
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
