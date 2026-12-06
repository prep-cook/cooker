//! Source: 546ca49d ck-server/tests/model_updater.rs and inference/model_updater.rs.
//! Isolated process-wide registry and local catalog sources; no published provider traffic.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::http::StatusCode;
use axum::response::IntoResponse;
use ck_model_catalog::catalog_sources::{Catalog, EMBED};
use ck_provider::registry::{MODELS_JSON, catalog_generation, codex_client_models, devin, pinned};

const MODEL: &str = "claude-r8-fallback-catalog";
const DEADLINE: Duration = Duration::from_secs(5);

fn fixture() -> String {
    let mut root: serde_json::Value = serde_json::from_str(MODELS_JSON).unwrap();
    let mut model = root["claude"][0].clone();
    model["id"] = MODEL.into();
    root["claude"].as_array_mut().unwrap().push(model);
    root["meta"] = serde_json::json!([]);
    root.to_string()
}

#[test]
fn internal_catalog_sources_are_rejected_in_yaml() {
    for field in ["catalog", "codex-catalog", "devin-catalog"] {
        for internal in [EMBED, "disabled"] {
            let Err(failure) = ck_config::Config::parse(&format!("models: {{{field}: {internal}}}")) else {
                panic!("internal source was accepted as YAML configuration: {field}={internal}");
            };
            assert!(failure.to_string().contains(&format!("models.{field}")), "{failure:#}");
        }
    }
}

#[tokio::test]
async fn embedded_effective_source_returns_the_compiled_catalog_bytes() {
    for (catalog, embedded) in [
        (Catalog::Models, MODELS_JSON.as_bytes()),
        (Catalog::Codex, codex_client_models::CLIENT_MODELS_JSON.as_bytes()),
        (Catalog::Devin, devin::EMBEDDED),
    ] {
        assert_eq!(catalog.fetch(EMBED).await.as_deref(), Some(embedded), "{catalog:?}");
    }
}

#[tokio::test]
async fn refresh_skips_failing_sources_and_swaps_a_changed_catalog() {
    let hits = Arc::new(AtomicUsize::new(0));
    let app = axum::Router::new().route(
        "/{name}",
        axum::routing::get({
            let hits = hits.clone();
            move |axum::extract::Path(name): axum::extract::Path<String>| {
                hits.fetch_add(1, Ordering::Relaxed);
                async move {
                    match name.as_str() {
                        "down" => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                        "invalid" => r#"{"claude":[{"id":"duplicate"},{"id":"duplicate"}]}"#.into_response(),
                        "oversize" => format!("{}{}", fixture(), " ".repeat(8 << 20)).into_response(),
                        "modified" => fixture().into_response(),
                        _ => StatusCode::NOT_FOUND.into_response(),
                    }
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mock = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let models = Catalog::Models;
    let generation = catalog_generation();
    let meta = pinned().channel("meta").len();
    let [down, invalid, oversize, modified] =
        ["down", "invalid", "oversize", "modified"].map(|s| format!("{base}/{s}"));
    assert!(pinned().lookup(MODEL).is_none());
    let failed = [&*down, &invalid, &oversize];
    assert!(
        tokio::time::timeout(DEADLINE, models.fetch_candidates(&failed))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        models
            .publish(br#"{"claude":[{"id":"duplicate"},{"id":"duplicate"}]}"#)
            .is_err()
    );
    assert_eq!(catalog_generation(), generation);
    let data = tokio::time::timeout(DEADLINE, models.fetch_candidates(&[&down, &invalid, &modified]))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(hits.load(Ordering::Relaxed), 6);
    models.publish(&data).unwrap();
    assert_eq!(catalog_generation(), generation + 1);
    assert!(pinned().lookup(MODEL).is_some());
    assert_eq!(pinned().channel("meta").len(), meta);
    models.publish(&data).unwrap();
    assert_eq!(catalog_generation(), generation + 1);
    mock.abort();
}
