//! The `/admin/v1` routes are gone, and a write of `/admin/v0` whose condition is
//! missing or stale changes nothing.

use super::*;
use wreq::Method;

#[tokio::test]
async fn the_old_configuration_routes_answer_404() {
    let f = Fixture::new("moved", false).await;
    let head = f.head();
    for (method, path) in [
        (Method::GET, "r/setting"),
        (Method::GET, "r/setting/routing"),
        (Method::PUT, "r/setting/routing"),
        (Method::PATCH, "r/setting/routing"),
        (Method::DELETE, "r/setting/routing"),
        (Method::POST, "apply"),
        (Method::GET, "effective/config"),
        (Method::GET, "revisions"),
        (Method::GET, "revisions/1"),
        (Method::POST, "revisions/1/restore"),
        (Method::GET, "export"),
        (Method::POST, "import"),
        (Method::GET, "credentials"),
        (Method::POST, "credentials/batch"),
    ] {
        let old = format!("/admin/v1/{path}");
        let request = f
            .request(method.clone(), &old)
            .header("if-match", format!("\"{head}\""));
        let response = request.json(&json!({"ops": []})).send().await.unwrap();
        assert_eq!(response.status(), 404, "{method} {old}");
    }
    assert_eq!(f.head(), head);
}

#[tokio::test]
async fn a_write_with_a_missing_or_stale_condition_changes_nothing() {
    let f = Fixture::new("stale-writes", false).await;
    let held = br#"{"type":"claude","access_token":"held-fixture"}"#;
    let other = br#"{"type":"claude","access_token":"other-fixture"}"#;
    let batch = "/admin/v0/credential-sources/batch";
    let seeded = f
        .request(Method::POST, batch)
        .json(&json!({"documents": [new_document("held.json", held)]}));
    assert_eq!(seeded.send().await.unwrap().status(), 200);
    let (_, export) = f.export().await;
    let database = f.state.config_store().path().unwrap().to_owned();
    let before = std::fs::read(&database).unwrap();
    let routing = "/admin/v0/config/resources/setting/routing";
    let patch = json!({"retry": {"request-retry": 9}});
    let op = json!({"op": "set", "path": "routing/retry/request-retry", "value": 9});
    for (method, path, body) in [
        (Method::PUT, routing, json!({"spec": patch})),
        (Method::PATCH, routing, patch.clone()),
        (Method::DELETE, routing, Value::Null),
        (Method::POST, "/admin/v0/config/apply", json!({"ops": [op]})),
        (Method::POST, "/admin/v0/config/import", export),
        (Method::POST, "/admin/v0/config/revisions/1/restore", Value::Null),
    ] {
        let write = || f.request(method.clone(), path).json(&body);
        rejected(write().send().await.unwrap(), 428, "precondition_required").await;
        let stale = write().header("if-match", "\"999999\"");
        rejected(stale.send().await.unwrap(), 412, "precondition_failed").await;
        assert_eq!(std::fs::read(&database).unwrap(), before, "{method} {path}");
    }
    let unnamed = batch_document("held.json", other);
    let stale = replacing("held.json", other, other);
    // The first item alone would be admitted: the batch is refused as a whole.
    let first = new_document("first.json", other);
    for (body, status, code) in [
        (json!({"documents": [first, unnamed]}), 428, "precondition_required"),
        (json!({"documents": [first, stale]}), 412, "precondition_failed"),
        (
            json!({"deletions": [{"name": "held.json"}]}),
            428,
            "precondition_required",
        ),
        (
            json!({"deletions": [{"name": "held.json", "if_match": "00".repeat(32)}]}),
            412,
            "precondition_failed",
        ),
    ] {
        let request = f.request(Method::POST, batch).json(&body);
        rejected(request.send().await.unwrap(), status, code).await;
        assert_eq!(std::fs::read(&database).unwrap(), before, "{body}");
        assert_eq!(download_credential(&f, "held.json").await, held);
    }
}
