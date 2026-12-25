//! Error answers of `/admin/v0` through the router: the common schema, for every code
//! a test can cause cheaply. Registration is checked where the answer is built
//! (`admin::codes`); `invalid_credential_target` is covered by that module's source
//! check alone.

use super::{Fixture, KEY, new_document};
use serde_json::{Value, json};

/// The one admin error format: `errors` holds one object with the fields every answer
/// carries, and `resource`, `pointer` and `pointers` only where they apply. Returns it.
pub(super) fn assert_common(body: &Value) -> &Value {
    let fields = body.as_object().expect("an error answer is an object");
    assert_eq!(fields.keys().collect::<Vec<_>>(), ["errors"], "{body}");
    let [error] = body["errors"].as_array().expect("an array").as_slice() else {
        panic!("one error: {body}");
    };
    let mut names: Vec<&str> = error.as_object().unwrap().keys().map(String::as_str).collect();
    names.retain(|name| !["pointer", "pointers", "resource"].contains(name));
    names.sort_unstable();
    assert_eq!(
        names,
        ["code", "detail", "links", "request_id", "status", "title"],
        "{body}"
    );
    for name in ["code", "detail", "request_id", "title"] {
        assert!(error[name].is_string(), "{body}");
    }
    assert!(error["status"].is_u64(), "{body}");
    assert_eq!(error["links"], json!([]), "{body}");
    for name in ["pointer", "resource"] {
        assert!(error.get(name).is_none_or(Value::is_string), "{body}");
    }
    assert!(
        error
            .get("pointers")
            .is_none_or(|list| list.as_array().is_some_and(|a| !a.is_empty())),
        "{body}"
    );
    error
}

async fn answers(request: wreq::RequestBuilder, status: u16, code: &str) {
    super::rejected(request.send().await.unwrap(), status, code).await;
}

#[tokio::test]
async fn request_errors_use_the_common_schema() {
    use wreq::Method;
    let f = Fixture::new("error-schema-request", false).await;
    let get = |path: &str| f.request(Method::GET, path);
    let post = |path: &str| f.request(Method::POST, path);
    let put = |path: &str| f.request(Method::PUT, path).json(&json!({"spec": {}}));
    let (tag, _) = f.export().await;
    let routing = "/admin/v0/config/resources/setting/routing";

    answers(f.client.get(format!("{}{routing}", f.base)), 401, "unauthorized").await;
    let trusted = Fixture::new("error-schema-remote", true).await;
    let forwarded = trusted
        .request(Method::GET, routing)
        .header("x-forwarded-for", "203.0.113.5");
    answers(forwarded, 403, "forbidden").await;
    answers(put(routing).header("if-match", "1"), 400, "invalid_if_match").await;
    answers(put(routing).header("if-none-match", "x"), 400, "invalid_if_none_match").await;
    answers(
        put(routing).header("if-match", "\"999999\""),
        412,
        "precondition_failed",
    )
    .await;
    answers(post("/admin/v0/config/import").body("{}"), 428, "precondition_required").await;
    answers(get("/admin/v0/config/revisions/x"), 400, "invalid_path").await;
    answers(get("/admin/v0/config/revisions?limit=x"), 400, "invalid_query").await;
    answers(get("/admin/v0/config/revisions/999999"), 404, "not_found").await;
    answers(get("/admin/v0/config/resources/setting/absent"), 404, "not_found").await;
    answers(get("/admin/v0/config/resources/absent"), 404, "unknown_kind").await;
    let broken = post("/admin/v0/config/apply").header("if-match", &tag).body("{");
    answers(broken, 400, "invalid_body").await;
    let import = |content_type: &str, body: Value| {
        let request = post("/admin/v0/config/import").header("if-match", &tag);
        request.header("content-type", content_type).body(body.to_string())
    };
    answers(import("text/csv", json!({})), 415, "unsupported_media_type").await;
    let export = json!({"format": "other", "version": 1, "revision": 1, "resources": []});
    answers(import("application/json", export), 422, "invalid_export").await;
    let export = json!({"format": "cooker-config", "version": 1, "revision": 1,
        "resources": [{"kind": "absent", "id": "x", "spec": {}}]});
    answers(import("application/json", export), 422, "unknown_kind").await;
}

#[tokio::test]
async fn commit_and_credential_errors_use_the_common_schema() {
    use wreq::Method;
    let f = Fixture::new("error-schema-commit", false).await;
    let apply = |op: Value| {
        f.request(Method::POST, "/admin/v0/config/apply")
            .header("if-match", format!("\"{}\"", f.head()))
            .json(&json!({"ops": [op]}))
    };
    let batch = |body: Value| {
        f.request(Method::POST, "/admin/v0/credential-sources/batch")
            .json(&body)
    };
    let provider = "/admin/v0/config/resources/provider/schema";
    let put = async |spec: Value| {
        let request = f.write(Method::PUT, provider).await;
        request.json(&json!({"spec": spec}))
    };

    let order = json!({"op": "move", "kind": "setting", "id": "routing"});
    answers(apply(order), 400, "unordered_kind").await;
    let spec = json!({"type": "claude", "base-url": "http://127.0.0.1:1", "keys": [{"api-key": "schema-secret"}]});
    assert_eq!(put(spec).await.send().await.unwrap().status(), 200);
    let both = json!({"op": "move", "kind": "provider", "id": "schema", "before": "schema", "after": "schema"});
    answers(apply(both), 400, "invalid_move").await;
    let moved = json!({"type": "claude", "base-url": "http://127.0.0.1:2", "keys": [{"api-key": "$secret"}]});
    answers(put(moved).await, 422, "secret_destination_changed").await;
    answers(put(json!({"type": 1})).await, 422, "invalid_config").await;
    answers(batch(json!({})), 400, "invalid_credential_batch").await;
    let invalid = json!({"documents": [new_document("x.json", b"not json")]});
    answers(batch(invalid), 400, "invalid_credential").await;

    let _blocked = crate::testing::block_checkpoint_install(f.state.config_store());
    let patch = f
        .write(Method::PATCH, "/admin/v0/config/resources/setting/routing")
        .await;
    answers(patch.json(&json!({"retry": {"request-retry": 9}})), 500, "store_failed").await;
}

#[tokio::test]
async fn guard_and_body_errors_use_the_common_schema() {
    let f = Fixture::new("error-schema-guard", false).await;
    let oversized = format!(
        "POST /admin/v0/config/apply HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {KEY}\r\n\
         If-Match: \"1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        super::BODY_LIMIT + 1
    );
    let answer = super::raw_http(&f.base, &oversized).await;
    assert!(answer.starts_with("HTTP/1.1 413"), "{answer}");
    let body: Value = serde_json::from_str(answer.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(assert_common(&body)["code"], "body_too_large");

    f.state.begin_shutdown();
    let stopped = f.request(wreq::Method::GET, "/admin/v0/config/export");
    answers(stopped, 503, "shutting_down").await;
}

/// The whole object, so no field's text or presence can drift. The answer is built on a
/// blocking thread.
#[tokio::test]
async fn an_error_answer_names_its_request_and_its_catalog_meaning() {
    let f = Fixture::new("error-schema-whole", false).await;
    let response = f
        .request(wreq::Method::GET, "/admin/v0/config/resources/setting/absent")
        .send()
        .await
        .unwrap();
    let id = response.headers()["x-request-id"].to_str().unwrap().to_owned();
    assert_eq!(uuid::Uuid::parse_str(&id).unwrap().get_version_num(), 7);
    let body: Value = response.json().await.unwrap();
    let error = json!({"request_id": id, "code": "not_found", "status": 404,
        "title": "the resource or revision does not exist", "detail": "no such resource",
        "links": [], "resource": "setting/absent"});
    assert_eq!(body, json!({"errors": [error]}));

    let ok = f
        .request(wreq::Method::GET, "/admin/v0/config/export")
        .send()
        .await
        .unwrap();
    assert_ne!(ok.headers()["x-request-id"], id.as_str(), "every answer has its own id");
}

#[tokio::test]
async fn paths_and_methods_without_a_route_use_the_common_schema() {
    use wreq::Method;
    let f = Fixture::new("error-schema-route", false).await;
    answers(f.request(Method::GET, "/admin/v0/nothing"), 404, "unknown_route").await;
    answers(
        f.request(Method::DELETE, "/admin/v0/config/export"),
        404,
        "unknown_route",
    )
    .await;
    let unkeyed = f.client.get(format!("{}/admin/v0", f.base)).send().await.unwrap();
    assert!(!unkeyed.headers().contains_key("x-ck-published-revision"));
    super::rejected(unkeyed, 404, "unknown_route").await;
    // Other routes keep their answers and get no id.
    let other = f.request(Method::GET, "/v8/management/nothing").send().await.unwrap();
    assert!(!other.headers().contains_key("x-request-id"));
    assert_eq!(other.text().await.unwrap(), "");
}
