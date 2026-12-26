//! `Ck-API-Version`: which answers name it, what a request that names another one gets, and
//! `GET /admin`. Loopback only.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Request};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::from_fn_with_state;
use axum::routing::post;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::tests::{Served, served};
use super::{API_VERSION, document};
use crate::management::api::access;

const KEY: &str = "v0-test-key";
const LATEST: &str = "/admin/v0/server/latest-version";
const OTHER: &str = "0.1";

/// The status, the headers and the body of one request from this machine, with one
/// `Ck-API-Version` header per value of `versions`.
async fn call(
    app: &Router,
    method: Method,
    path: &str,
    key: Option<&str>,
    versions: &[&str],
) -> (StatusCode, HeaderMap, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost")
        .extension(ConnectInfo(SocketAddr::from((Ipv4Addr::LOCALHOST, 1))));
    if let Some(key) = key {
        request = request.header(header::AUTHORIZATION, format!("Bearer {key}"));
    }
    for version in versions {
        request = request.header("Ck-API-Version", *version);
    }
    let response = app.clone().oneshot(request.body(Body::empty()).unwrap()).await.unwrap();
    let (status, headers) = (response.status(), response.headers().clone());
    let body = axum::body::to_bytes(response.into_body(), 1 << 16).await.unwrap();
    (status, headers, serde_json::from_slice(&body).unwrap_or_default())
}

/// Update checks are off, so that the one operation answers without a release page.
fn server(key: &str) -> Served {
    served(key, "http://127.0.0.1:1/latest", true)
}

fn named(headers: &HeaderMap) -> Vec<&str> {
    let values = headers.get_all("ck-api-version").iter();
    values.map(|value| value.to_str().unwrap()).collect()
}

#[tokio::test]
async fn every_v0_answer_names_the_version() {
    let on = server(KEY);
    for (method, path, key, status) in [
        // The handler's own answer, the guard's refusal and an unknown route.
        (Method::GET, LATEST, Some(KEY), 503),
        (Method::GET, LATEST, None, 401),
        (Method::GET, "/admin/v0/nothing", None, 404),
        (Method::OPTIONS, LATEST, None, 204),
        (Method::GET, "/admin", None, 200),
    ] {
        let (answered, headers, _) = call(&on.app, method, path, key, &[]).await;
        assert_eq!(
            (answered.as_u16(), named(&headers)),
            (status, vec![API_VERSION]),
            "{path}"
        );
    }
    for path in ["/v8/management/nothing", "/v0/management/config"] {
        let (_, headers, _) = call(&on.app, Method::GET, path, Some(KEY), &[]).await;
        assert_eq!(named(&headers), Vec::<&str>::new(), "{path}");
    }

    let unset = server("");
    let (status, headers, _) = call(&unset.app, Method::GET, LATEST, None, &[]).await;
    assert_eq!((status.as_u16(), named(&headers)), (403, vec![API_VERSION]));

    on.state.begin_shutdown();
    let (status, headers, body) = call(&on.app, Method::GET, LATEST, Some(KEY), &[]).await;
    assert_eq!(body["errors"][0]["code"], "shutting_down", "{body}");
    assert_eq!((status.as_u16(), named(&headers)), (503, vec![API_VERSION]));
}

#[tokio::test]
async fn a_body_over_the_limit_names_the_version() {
    let rt = crate::testing::runtime("server: {max-request-body-bytes: 4}\n").await;
    let app = crate::http::body_limit::layer(&rt, Router::new());
    let app = crate::observability::api::router(&rt, app);
    let request = Request::post(LATEST).body(Body::from("12345")).unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(named(response.headers()), [API_VERSION]);
}

#[tokio::test]
async fn another_version_or_several_are_refused_with_406() {
    let on = server(KEY);
    let detail = format!("this server speaks Ck-API-Version {API_VERSION}; send that value once, or no such header");
    let listed = format!("{API_VERSION}, {API_VERSION}");
    let refused: [&[&str]; 6] = [
        &[OTHER],
        &["1.0"],
        &[""],
        &[&listed],
        &[API_VERSION, API_VERSION],
        &[API_VERSION, OTHER],
    ];
    // Known and unknown routes alike, with a key and without: the key is not looked at.
    for (path, key) in [(LATEST, Some(KEY)), (LATEST, None), ("/admin/v0/nothing", None)] {
        for versions in refused {
            let (status, headers, body) = call(&on.app, Method::GET, path, key, versions).await;
            let error = &body["errors"][0];
            assert_eq!(status, StatusCode::NOT_ACCEPTABLE, "{path} {versions:?} {body}");
            assert_eq!(named(&headers), [API_VERSION], "{path}");
            assert_eq!(error["code"], "api.version_mismatch", "{body}");
            assert_eq!(error["title"], "the request names another version of the API", "{body}");
            assert_eq!(error["detail"], detail.as_str(), "{body}");
            assert_eq!(error["request_id"], headers["x-request-id"].to_str().unwrap(), "{body}");
            assert_eq!(headers[header::CACHE_CONTROL], "no-store");
            assert!(!headers.contains_key("x-ck-version"), "{path}");
        }
    }
    // The version itself, and no header at all, are served as before.
    for versions in [&[API_VERSION][..], &[]] {
        let (status, _, body) = call(&on.app, Method::GET, LATEST, Some(KEY), versions).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{versions:?} {body}");
        assert_eq!(body["errors"][0]["code"], "update_check_disabled", "{body}");
    }
    // Outside `/admin/v0` the header means nothing.
    for (path, served) in [
        ("/admin", StatusCode::OK),
        ("/v8/management/nothing", StatusCode::NOT_FOUND),
    ] {
        let (status, _, body) = call(&on.app, Method::GET, path, Some(KEY), &[OTHER]).await;
        assert_eq!(status, served, "{path} {body}");
    }
    // A disabled server says what it says to every request, as `GET /admin` says nothing.
    let unset = server("");
    let (status, _, body) = call(&unset.app, Method::GET, LATEST, None, &[OTHER]).await;
    assert_eq!(
        (status.as_u16(), &body["errors"][0]["code"]),
        (403, &json!("forbidden"))
    );
}

/// A write under `/admin/v0` behind the two layers that the served routes have.
#[tokio::test]
async fn another_version_changes_nothing() {
    let on = server(KEY);
    let writes = Arc::new(AtomicUsize::new(0));
    let counted = writes.clone();
    let write = post(move || async move {
        counted.fetch_add(1, Ordering::SeqCst);
        StatusCode::NO_CONTENT
    });
    let app = Router::new()
        .route(
            "/admin/v0/test-write",
            write.route_layer(from_fn_with_state(on.state.clone(), access::guard)),
        )
        .layer(from_fn_with_state(on.state.clone(), access::owned))
        .with_state(on.state.clone());
    let path = "/admin/v0/test-write";
    let (status, _, body) = call(&app, Method::POST, path, Some(KEY), &[OTHER]).await;
    assert_eq!(status, StatusCode::NOT_ACCEPTABLE, "{body}");
    assert_eq!(writes.load(Ordering::SeqCst), 0);
    let (status, _, body) = call(&app, Method::POST, path, Some(KEY), &[API_VERSION]).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(writes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn get_admin_reports_the_version_without_a_key() {
    let on = server(KEY);
    let (status, headers, body) = call(&on.app, Method::GET, "/admin", None, &[]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let links = json!([{"rel": "self", "href": "admin/v0"}]);
    let v0 = json!({"id": "v0", "status": "EXPERIMENTAL", "version": API_VERSION, "links": links});
    assert_eq!(body, json!({"versions": [v0], "passkeys": false}));
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert!(headers.contains_key("x-request-id"));

    let detail = "no route answers this path and method";
    let unset = server("");
    for (app, method) in [(&unset.app, Method::GET), (&on.app, Method::POST)] {
        let (status, _, body) = call(app, method, "/admin", None, &[]).await;
        let error = &body["errors"][0];
        assert_eq!(
            (status.as_u16(), &error["code"]),
            (404, &json!("unknown_route")),
            "{body}"
        );
        assert_eq!(error["detail"], detail, "{body}");
    }
}

#[test]
fn the_document_describes_the_version_headers_once() {
    let api: Value = serde_json::from_str(&document()).unwrap();
    assert_eq!(api["info"]["version"], API_VERSION);
    assert_eq!(api["components"]["schemas"]["ApiVersion"]["enum"], json!([API_VERSION]));
    let parameter = json!({"$ref": "#/components/parameters/ApiVersion"});
    let header = json!({"$ref": "#/components/headers/ApiVersion"});
    assert_eq!(
        api["components"]["responses"]["Errors"]["headers"]["Ck-API-Version"],
        header
    );
    let mut versioned = 0;
    for (path, item) in api["paths"].as_object().unwrap() {
        for (method, operation) in item.as_object().unwrap() {
            let name = format!("{method} {path}");
            let v0 = path.starts_with("/admin/v0/");
            versioned += usize::from(v0);
            let sent = operation["parameters"].as_array();
            assert_eq!(sent.is_some_and(|all| all.contains(&parameter)), v0, "{name}");
            assert_eq!(operation["responses"]["406"].is_object(), v0, "{name}");
            for response in operation["responses"].as_object().unwrap().values() {
                if response.get("$ref").is_none() {
                    assert_eq!(response["headers"]["Ck-API-Version"], header, "{name}");
                }
            }
        }
    }
    assert!(versioned > 0);
}
