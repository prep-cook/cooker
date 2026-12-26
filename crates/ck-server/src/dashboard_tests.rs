//! `/management.html` answers the dashboard the build embedded, or the page that says it has
//! none (build.rs, `CK_DASHBOARD_BUILT`), and the server answers every route it calls.

use std::collections::BTreeSet;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::StatusCode;
use tower::ServiceExt as _;

use super::app;
use super::authz_tests::states;
use crate::management::api as management;

const BUILT: &str = env!("CK_DASHBOARD_BUILT");

async fn get(app: &Router, uri: &str) -> (StatusCode, String) {
    let request = Request::get(uri).body(Body::empty()).unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 1 << 24).await.unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

#[tokio::test]
async fn the_management_page_matches_the_build() {
    // CI builds the dashboard first, so the other case there is a broken build.
    if std::env::var_os("CK_TEST_NO_SKIP").is_some() {
        assert_eq!(BUILT, "1");
    }
    let (_rt, state) = states();
    let app = management::router(state);
    // The second address is where the safe-mode warning page leads.
    for uri in ["/management.html", "/management.html?safe-mode=configure"] {
        let (status, page) = get(&app, uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        if BUILT == "1" {
            let script = page.split("src=\"").nth(1).and_then(|rest| rest.split('"').next());
            // Vite's base is "./": the page names its files relative to itself.
            let script = script
                .and_then(|src| src.strip_prefix('.'))
                .expect("a script of its own");
            let (status, _) = get(&app, script).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
        } else {
            assert!(page.contains("This build has no dashboard"), "{uri}");
            assert!(!page.contains("<script"), "{uri}");
        }
    }
}

/// No page may frame the dashboard, and a browser takes its files for the type they name.
#[tokio::test]
async fn the_dashboard_refuses_frames_and_type_guessing() {
    let (_rt, state) = states();
    let request = Request::get("/management.html").body(Body::empty()).unwrap();
    let response = management::router(state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-security-policy"], "frame-ancestors 'none'");
    assert_eq!(response.headers()["x-content-type-options"], "nosniff");
}

#[test]
fn package_metadata_is_not_embedded() {
    let metadata = |name: &&&str| matches!(**name, "/manifest.json" | "/licenses.json");
    assert_eq!(management::DASHBOARD_FILES.iter().find(metadata), None);
}

/// The dashboard's own route table (`{method:"GET",path:"/session"}`), read from its scripts.
/// The API version covers the routes in `api/openapi.json`; this also covers the others.
#[tokio::test]
async fn the_server_has_every_route_the_dashboard_calls() {
    if BUILT != "1" {
        return;
    }
    let (rt, state) = states();
    let app = app(rt, management::router(state));
    let call = regex::Regex::new(r#"\{method:["'`]([A-Z]+)["'`],path:["'`]([^"'`]+)["'`]\}"#).unwrap();
    let mut calls = BTreeSet::new();
    for file in management::DASHBOARD_FILES.iter().filter(|name| name.ends_with(".js")) {
        let (_, script) = get(&app, file).await;
        calls.extend(
            call.captures_iter(&script)
                .map(|found| (found[1].to_owned(), found[2].to_owned())),
        );
    }
    assert!(!calls.is_empty(), "no route table in the dashboard's scripts");
    let parameter = regex::Regex::new(r"\{\w+\}").unwrap();
    let mut missing = Vec::new();
    // Last, routes that no server has, one under each prefix: a guard that answers them, or
    // refusals of the requests before them, would hide a 404.
    let unknown =
        ["", "/admin/v0", "/admin/v1"].map(|under| ("GET".to_owned(), format!("{under}/dashboard-unregistered")));
    for (method, path) in calls.into_iter().chain(unknown.clone()) {
        let uri = parameter.replace_all(&path, "x").into_owned();
        let request = Request::builder().method(method.as_str()).uri(uri);
        // Without a key a route answers 401, and a path or method without one 404.
        let response = app.clone().oneshot(request.body(Body::empty()).unwrap()).await.unwrap();
        if response.status() == StatusCode::NOT_FOUND {
            missing.push((method, path));
        }
    }
    assert_eq!(
        missing, unknown,
        "the embedded dashboard calls routes this server lacks"
    );
}
