//! The committed document, what it must say about each operation, and the `/admin/v0`
//! routes through the served router. Loopback only.

use std::collections::BTreeSet;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Request};
use axum::http::{Method, StatusCode, header};
use ck_provider::executors::Executors;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::{API_VERSION, API_VERSION_HEADER, Management, document};
use crate::Runtime;
use crate::management::api::{self as management, Options};
use crate::store::config_store::ConfigStore;

mod contract;
mod credentials;
mod passkeys;
mod refusals;
mod session;
mod sign_ins;

const KEY: &str = "v0-test-key";
const VERSION: &str = "/admin/v0/server/latest-version";

#[test]
fn committed_openapi_document_is_current() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../api/openapi.json");
    let generated = document();
    if std::env::var_os("UPDATE_OPENAPI").is_some() {
        std::fs::write(&path, &generated).unwrap();
    }
    let committed = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        committed == generated,
        "api/openapi.json is out of date: run `UPDATE_OPENAPI=1 cargo test --locked -p ck-server --lib \
         committed_openapi` and commit it"
    );
}

/// The members of an object, none for anything else.
fn entries(node: &Value) -> impl Iterator<Item = (&String, &Value)> {
    node.as_object().into_iter().flatten()
}

/// The items of an array, none for anything else.
fn items(node: &Value) -> impl Iterator<Item = (usize, &Value)> {
    node.as_array().into_iter().flatten().enumerate()
}

/// Every place in the document that lacks a description: a parameter, a response, a
/// response header, a credential, a component schema or a field. It walks by the structure
/// of the document, so a field may have any name.
#[derive(Default)]
struct Undescribed(Vec<String>);

impl Undescribed {
    fn of(api: &Value) -> Vec<String> {
        let mut found = Self::default();
        for (path, item) in entries(&api["paths"]) {
            let at = format!("/paths/{path}");
            found.parameters(item, &at);
            for (method, operation) in entries(item) {
                let at = format!("{at}/{method}");
                found.parameters(operation, &at);
                found.content(&operation["requestBody"], &format!("{at}/requestBody"));
                for (status, response) in entries(&operation["responses"]) {
                    found.response(response, &format!("{at}/responses/{status}"));
                }
            }
        }
        for (kind, members) in entries(&api["components"]) {
            for (name, member) in entries(members) {
                let at = format!("/components/{kind}/{name}");
                match kind.as_str() {
                    "responses" => found.response(member, &at),
                    _ => found.require(member, &at),
                }
                found.schema(if kind == "schemas" { member } else { &member["schema"] }, &at);
                found.content(member, &at);
            }
        }
        found.0
    }

    fn require(&mut self, node: &Value, at: &str) {
        if node.get("$ref").is_none() && node["description"].as_str().is_none_or(str::is_empty) {
            self.0.push(at.to_owned());
        }
    }

    fn parameters(&mut self, node: &Value, at: &str) {
        for (i, parameter) in items(&node["parameters"]) {
            let at = format!("{at}/parameters/{i}");
            self.require(parameter, &at);
            self.schema(&parameter["schema"], &at);
        }
    }

    fn response(&mut self, node: &Value, at: &str) {
        self.require(node, at);
        for (name, header) in entries(&node["headers"]) {
            self.require(header, &format!("{at}/headers/{name}"));
        }
        self.content(node, at);
    }

    fn content(&mut self, node: &Value, at: &str) {
        for (kind, media) in entries(&node["content"]) {
            self.schema(&media["schema"], &format!("{at}/content/{kind}"));
        }
    }

    fn schema(&mut self, node: &Value, at: &str) {
        for (name, field) in entries(&node["properties"]) {
            let at = format!("{at}/properties/{name}");
            self.require(field, &at);
            self.schema(field, &at);
        }
        for key in ["items", "additionalProperties"] {
            if node[key].is_object() {
                self.schema(&node[key], &format!("{at}/{key}"));
            }
        }
        for key in ["allOf", "anyOf", "oneOf", "prefixItems"] {
            for (i, part) in items(&node[key]) {
                self.schema(part, &format!("{at}/{key}/{i}"));
            }
        }
    }
}

#[test]
fn fields_named_like_keywords_are_fields() {
    let field = |description: &str| json!({"type": "string", "description": description});
    let names = ["headers", "parameters", "properties", "responses", "schemas", "content"];
    let properties: serde_json::Map<String, Value> = names
        .map(|name| (name.to_owned(), field("Text.")))
        .into_iter()
        .collect();
    let mut api = json!({"components": {"schemas": {"Keywords": {
        "type": "object", "description": "A type.", "properties": properties}}}});
    assert_eq!(Undescribed::of(&api), Vec::<String>::new());
    api["components"]["schemas"]["Keywords"]["properties"]["headers"] = json!({"type": "object", "description": "Text.",
        "properties": {"type": {"type": "string"}}});
    assert_eq!(
        Undescribed::of(&api),
        ["/components/schemas/Keywords/properties/headers/properties/type"]
    );
}

#[test]
fn every_operation_is_complete() {
    let api: Value = serde_json::from_str(&document()).unwrap();
    let mut missing = Undescribed::of(&api);
    let mut ids = BTreeSet::new();
    for (path, item) in api["paths"].as_object().unwrap() {
        for (method, operation) in item.as_object().unwrap() {
            let name = format!("{method} {path}");
            for field in ["operationId", "summary", "description"] {
                if operation[field].as_str().is_none_or(str::is_empty) {
                    missing.push(format!("{name}: {field}"));
                }
            }
            if operation["tags"].as_array().is_none_or(Vec::is_empty) {
                missing.push(format!("{name}: tag"));
            }
            assert!(
                ids.insert(operation["operationId"].to_string()),
                "{name}: operationId used twice"
            );
            // What the layers in front of the handler answer.
            for status in ["413", "503"] {
                assert!(operation["responses"][status].is_object(), "{name} {status}");
            }
            // Only `GET /admin` and the callback that a provider sends a browser to need no key.
            let callback = path == "/admin/v0/sign-ins/callback";
            let open = path == "/admin" || callback;
            assert_eq!(operation["security"] == json!([{}]), open, "{name}: security");
            // A sign-out and the start of a sign-in with a passkey need the dashboard's header
            // alone, so they have a 403 and no 401.
            let header_alone = ["deleteSession", "startPasskeySignIn"];
            let no_credential = open || header_alone.iter().any(|id| operation["operationId"] == *id);
            for (status, absent) in [("401", no_credential), ("403", open && !callback)] {
                assert_eq!(operation["responses"][status].is_null(), absent, "{name} {status}");
                assert_eq!(operation["responses"][status].is_null(), absent, "{name} {status}");
            }
            for (status, response) in operation["responses"].as_object().unwrap() {
                let shared = response["$ref"] == "#/components/responses/Errors";
                assert_eq!(
                    shared,
                    !status.starts_with('2'),
                    "{name} {status}: an error answers `Errors`"
                );
                let response = if shared {
                    &api["components"]["responses"]["Errors"]
                } else {
                    response
                };
                assert!(response["headers"]["X-Request-Id"].is_object(), "{name} {status}");
            }
        }
    }
    assert!(!ids.is_empty());
    assert_eq!(missing, Vec::<String>::new(), "describe these");
}

pub(super) struct Served {
    /// Keeps the database file from being written for as long as the server is used.
    /// First, so that the file is back before the store that removes it is dropped.
    pub(super) blocked: Option<crate::testing::BlockedCheckpoint>,
    pub(super) app: Router,
    pub(super) state: Arc<Management>,
    /// What a case's request carries beside the key, such as a precondition of the state.
    pub(super) headers: Vec<(header::HeaderName, String)>,
    /// The lock of a document, for a case that needs it taken.
    pub(super) held: Option<std::fs::File>,
}

fn executors() -> Executors {
    Executors {
        claude: ck_provider::claude::ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
        codex: Default::default(),
        devices: Default::default(),
        openai: Default::default(),
        google: Default::default(),
    }
}

/// The served router with its access log, the management key [`KEY`] unless `key` is empty.
pub(super) fn served(key: &str, release_url: &str, update_check_disabled: bool) -> Served {
    let options = Options {
        management_password: Some(key.to_owned()),
        latest_release_url: Some(release_url.to_owned()),
        update_check_disabled: Some(update_check_disabled),
        ..Options::default()
    };
    served_with("config-version: 8\n", options, |_| {})
}

/// [`served`] of this stored config, with the credentials it configures. `prepare` gets the
/// runtime before the management state does.
pub(super) fn served_with(config: &str, options: Options, prepare: impl FnOnce(&Runtime)) -> Served {
    let store = Arc::new(ConfigStore::memory_with(config));
    let config = store.load().unwrap().config;
    let credentials = ck_provider::credentials::from_config(&config);
    let rt = crate::testing::management_runtime(config, credentials, executors());
    prepare(&rt);
    mounted(rt, store, options)
}

/// [`served`] over a given runtime and config store.
fn served_on(
    rt: Arc<crate::Runtime>,
    store: Arc<ConfigStore>,
    key: &str,
    release_url: &str,
    update_check_disabled: bool,
) -> Served {
    let options = Options {
        management_password: Some(key.to_owned()),
        latest_release_url: Some(release_url.to_owned()),
        update_check_disabled: Some(update_check_disabled),
        ..Options::default()
    };
    mounted(rt, store, options)
}

fn mounted(rt: Arc<crate::Runtime>, store: Arc<ConfigStore>, options: Options) -> Served {
    let state = Management::with_options(rt.clone(), store, options);
    let app = crate::app(rt.clone(), management::router(state.clone()));
    Served {
        app: crate::observability::api::router(&rt, app),
        state,
        headers: Vec::new(),
        blocked: None,
        held: None,
    }
}

impl Served {
    /// The status, the headers and the body of one request from this machine.
    async fn call(&self, method: Method, path: &str, key: Option<&str>) -> (StatusCode, axum::http::HeaderMap, String) {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "localhost")
            .extension(ConnectInfo(SocketAddr::from((Ipv4Addr::LOCALHOST, 1))));
        if let Some(key) = key {
            request = request.header(header::AUTHORIZATION, format!("Bearer {key}"));
        }
        let response = self
            .app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let (status, headers) = (response.status(), response.headers().clone());
        let body = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (status, headers, String::from_utf8(body.to_vec()).unwrap())
    }

    /// An error answer in full: its one entry, under the id of the response header.
    async fn refused(&self, method: Method, path: &str, key: Option<&str>, status: u16, code: &str, detail: &str) {
        let (answered, headers, body) = self.call(method, path, key).await;
        assert_eq!(answered.as_u16(), status, "{path}: {body}");
        assert_eq!(headers[header::CONTENT_TYPE], "application/json", "{path}");
        assert_eq!(headers[header::CACHE_CONTROL], "no-store", "{path}");
        let title = management::admin::codes::meaning(status, code).unwrap();
        let error = json!({"request_id": headers["x-request-id"].to_str().unwrap(), "code": code,
            "status": status, "title": title, "detail": detail, "links": []});
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap(),
            json!({"errors": [error]}),
            "{path}"
        );
    }
}

/// A loopback release list answering `status` with a JSON body.
async fn release_page(status: StatusCode, body: &'static str) -> String {
    let answer = move || async move { (status, [(header::CONTENT_TYPE, "application/json")], body) };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/latest", listener.local_addr().unwrap());
    let app = Router::new().route("/latest", axum::routing::get(answer));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

#[tokio::test]
async fn latest_version_answers_the_release_tag() {
    let releases = r#"[{"tag_name":"v1.2.3","draft":false,"published_at":"2026-05-01T00:00:00Z"}]"#;
    let server = served(KEY, &release_page(StatusCode::OK, releases).await, false);
    let (status, headers, body) = server.call(Method::GET, VERSION, Some(KEY)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!({"latest_version": "v1.2.3"})
    );
    assert_eq!(headers[header::CONTENT_TYPE], "application/json");
    assert_eq!(headers["ck-api-version"], API_VERSION);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(
        uuid::Uuid::parse_str(headers["x-request-id"].to_str().unwrap())
            .unwrap()
            .get_version_num(),
        7
    );
}

#[tokio::test]
async fn latest_version_errors_use_the_common_schema() {
    let missing = release_page(StatusCode::NOT_FOUND, "").await;
    let draft = r#"[{"tag_name":"v2.0.0","draft":true,"published_at":null}]"#;
    let unpublished = release_page(StatusCode::OK, draft).await;
    for (url, disabled, status, code, detail) in [
        (
            "http://127.0.0.1:1/latest",
            true,
            503,
            "update_check_disabled",
            "Update checks are disabled by CK_NO_UPDATE_CHECK=1.",
        ),
        (
            "http://127.0.0.1:0/latest",
            false,
            502,
            "request_failed",
            "Could not check the latest release.",
        ),
        (missing.as_str(), false, 502, "unexpected_status", "status 404"),
        (
            unpublished.as_str(),
            false,
            502,
            "invalid_response",
            "missing release version",
        ),
    ] {
        let server = served(KEY, url, disabled);
        server
            .refused(Method::GET, VERSION, Some(KEY), status, code, detail)
            .await;
    }
}

#[tokio::test]
async fn the_guard_and_shutdown_refuse_v0_in_the_common_schema() {
    let server = served(KEY, "http://127.0.0.1:1/latest", true);
    server
        .refused(
            Method::GET,
            VERSION,
            None,
            401,
            "unauthorized",
            "missing management key",
        )
        .await;
    server
        .refused(
            Method::GET,
            VERSION,
            Some("wrong"),
            401,
            "unauthorized",
            "invalid management key",
        )
        .await;
    server.state.begin_shutdown();
    let detail = "configuration service is shutting down";
    server
        .refused(Method::GET, VERSION, Some(KEY), 503, "shutting_down", detail)
        .await;

    let unset = served("", "http://127.0.0.1:1/latest", true);
    let detail = "management key not set: start the server with CK_MANAGEMENT_PASSWORD";
    unset
        .refused(Method::GET, VERSION, None, 403, "forbidden", detail)
        .await;
}

#[tokio::test]
async fn unrouted_v0_paths_and_the_old_forms_are_not_found() {
    let server = served(KEY, "http://127.0.0.1:1/latest", true);
    let detail = "no route answers this path and method";
    for (method, path) in [
        (Method::POST, VERSION),
        (Method::DELETE, VERSION),
        (Method::GET, "/admin/v0"),
        (Method::GET, "/admin/v0/nothing"),
        // The route has no other spelling.
        (Method::GET, "/admin/v0/latest-version"),
    ] {
        server.refused(method, path, None, 404, "unknown_route", detail).await;
    }
    let (status, headers, body) = server.call(Method::HEAD, VERSION, Some(KEY)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(!headers.contains_key(header::ALLOW));
    // Outside `/admin` a path without a route is no management path: the key is not asked for.
    for path in ["/v8/management/server/latest-version", "/v0/management/latest-version"] {
        let (status, headers, body) = server.call(Method::GET, path, None).await;
        assert_eq!((status, body.as_str()), (StatusCode::NOT_FOUND, ""), "{path}");
        assert!(!headers.contains_key("x-request-id"), "{path}");
        let (_, headers, _) = server.call(Method::OPTIONS, path, None).await;
        assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_HEADERS], "*", "{path}");
    }
    let (status, headers, _) = server.call(Method::OPTIONS, VERSION, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_HEADERS], "*, Authorization");
}
