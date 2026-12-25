use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use ck_server::store::config_store::ConfigStore;

use super::{Client, Value};

pub(super) fn credential_batch_responses(followed: &Arc<AtomicUsize>) -> axum::Router {
    let observed = followed.clone();
    axum::Router::new()
        .route(
            "/admin/v0/credential-sources/batch",
            axum::routing::post(|| async { axum::response::Redirect::to("/forged-receipt") }),
        )
        .route(
            "/admin/v0/config/revisions",
            axum::routing::get(|| async { axum::Json(serde_json::json!({"revisions": [{"rev": 1}]})) }),
        )
        .route(
            "/admin/v0/config/apply",
            axum::routing::post(|| async { axum::response::Redirect::to("/forged-receipt") }),
        )
        .route(
            "/admin/v0/credential-sources",
            axum::routing::get(|| async { axum::response::Redirect::to("/forged-receipt") }),
        )
        .route(
            "/admin/v0/config/export",
            axum::routing::get(|| async { axum::response::Redirect::to("/forged-receipt") }),
        )
        .route(
            "/admin/v0/config/resources/setting/{id}",
            axum::routing::get(|| async { axum::response::Redirect::to("/forged-receipt") }),
        )
        .route(
            "/forged-receipt",
            axum::routing::get(move || {
                let observed = observed.clone();
                async move {
                    observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    axum::Json(serde_json::json!({"status": "ok", "saved": 1}))
                }
            }),
        )
        .route(
            "/wrong/admin/v0/credential-sources/batch",
            axum::routing::post(|| async { axum::Json(serde_json::json!({"status": "ok", "saved": 0})) }),
        )
}

pub(super) async fn reject_uncommitted_settings(base: &str, store: &ConfigStore, seen: &AtomicUsize, revision: u64) {
    for (status, moved) in [
        (301, true),
        (302, true),
        (303, true),
        (307, true),
        (308, true),
        (301, false),
        (302, false),
        (303, false),
        (307, false),
        (308, false),
        (200, false),
        (202, false),
    ] {
        let location = moved.then(|| format!("{base}/admin/v0/config/effective"));
        let body = if status == 200 {
            "{}".to_owned()
        } else {
            serde_json::json!({"revision":revision}).to_string()
        };
        let entry = axum::Router::new().fallback(move || {
            let (location, body) = (location.clone(), body.clone());
            async move {
                let mut reply = axum::response::Response::builder()
                    .status(status)
                    .header("content-type", "application/json");
                if let Some(location) = location {
                    reply = reply.header("location", location);
                }
                reply.body(axum::body::Body::from(body)).unwrap()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = format!("http://{}", listener.local_addr().unwrap());
        let redirect = tokio::spawn(async move { axum::serve(listener, entry).await.unwrap() });
        let client = Client::new(&at, "fake-owner-key");
        let result = client
            .put_field("observability/logs/debug", Value::Bool(true), revision)
            .await;
        drop(client);
        redirect.abort();
        assert!(redirect.await.unwrap_err().is_cancelled());
        assert!(
            result.is_err(),
            "uncommitted response {status} (Location={moved}) was acknowledged"
        );
        assert_eq!(seen.load(Ordering::SeqCst), 0, "owner write followed a redirect");
        assert_eq!(store.load().unwrap().rev, revision);
        assert_eq!(
            store.load().unwrap().config.document["observability"]["logs"]["debug"].as_bool(),
            Some(false)
        );
    }
}
