//! `vertex_go.json::sa_imagen_predict` through the real HTTP action/router.

#[path = "../../../../ck-provider/tests/support/vertex_imagen.rs"]
mod google_fixture;

use super::*;
use serde_json::Value;
use std::{os::unix::fs::DirBuilderExt, path::PathBuf};

struct Private(PathBuf);
impl Drop for Private {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

#[tokio::test]
async fn imagen_http_service_account_buffers_the_recorded_request_and_response() {
    let google = google_fixture::GoogleProxy::start(vec![google_fixture::TOKEN, google_fixture::PREDICTIONS]).await;
    let fixture = google_fixture::scenario("sa_imagen_predict");
    let model = fixture["model"].as_str().unwrap();
    let dir = Private(PathBuf::from(format!(
        "/var/tmp/public-http-vertex-{}",
        uuid::Uuid::new_v4().simple()
    )));
    std::fs::DirBuilder::new().mode(0o700).create(&dir.0).unwrap();
    let store = Arc::new(crate::testing::config_store(&dir.0.join("cooker.db")).unwrap());
    let db = crate::store::credential_store::CredentialDb::initialize(store).unwrap();
    let mut config = ck_config::Config::parse("access:\n  api-keys: [test-key]\n").unwrap();
    config.auth_dir = db.auth_dir();
    let auth_file = config.auth_dir.join("test-vertex.json");
    let credentials = vec![
        ck_provider::credentials::from_document(&config.auth_dir, &auth_file, google.metadata())
            .unwrap()
            .unwrap(),
    ];
    let streams = ck_stream::Store::open(ck_stream::Config::from_environment().unwrap()).unwrap();
    let control = crate::testing::control(Arc::new(config)).await;
    let mut rt = Runtime::new(control, streams, credentials, db).unwrap();
    Arc::get_mut(&mut rt).unwrap().executors.google.vertex = google.executor();
    let app = crate::http::body_limit::layer(&rt, crate::router(rt.clone()));
    let app = crate::observability::api::router(&rt, app);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(async {
            let _ = stopped.await;
        })
        .await
        .unwrap();
    });
    let response = wreq::Client::new()
        .post(format!("http://{addr}/v1beta/models/{model}:generateContent"))
        .header("x-goog-api-key", "test-key")
        .header("content-type", "application/json")
        .body(fixture["payload"].as_str().unwrap().to_owned())
        .send()
        .await
        .unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    assert_eq!(status.as_u16(), 200, "{text}");
    let mut actual: Value = serde_json::from_str(&text).unwrap();
    let mut expected = google_fixture::recorded_output("sa_imagen_predict");
    assert!(actual["responseId"].as_str().unwrap().starts_with("imagen-"));
    actual.as_object_mut().unwrap().remove("responseId");
    expected.as_object_mut().unwrap().remove("responseId");
    assert_eq!(actual, expected);
    let requests = google.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].0, "/token");
    assert_eq!(
        requests[1].0,
        format!("/v1/projects/proj/locations/us-central1/publishers/google/models/{model}:predict")
    );
    assert_eq!(
        requests[1].1,
        google_fixture::recorded_predict_text("sa_imagen_predict").as_bytes()
    );
    stop.send(()).unwrap();
    server.await.unwrap();
    rt.begin_shutdown();
    rt.finish_shutdown().await.unwrap();
}
