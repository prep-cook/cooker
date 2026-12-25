//! Resource writes, their preconditions and dry runs.

use super::*;

#[tokio::test]
async fn validation_faults_locate_fields() {
    let f = Fixture::new("validation-pointers", false).await;
    let fault = rejected(
        f.write(wreq::Method::PUT, "/admin/v0/config/resources/setting/observability")
            .await
            .json(&json!({"spec": {"logs": {"debug": []}}}))
            .send()
            .await
            .unwrap(),
        422,
        "invalid_config",
    )
    .await;
    assert_eq!(fault["resource"], "setting/observability");
    assert_eq!(fault["pointer"], "/logs/debug");
    // The plugin kind is gone: its resource paths answer the ordinary unknown kind.
    for method in [
        wreq::Method::GET,
        wreq::Method::PUT,
        wreq::Method::PATCH,
        wreq::Method::DELETE,
    ] {
        rejected(
            f.request(method, "/admin/v0/config/resources/plugin/opaque")
                .json(&json!({"spec": {}}))
                .send()
                .await
                .unwrap(),
            404,
            "unknown_kind",
        )
        .await;
    }
}

#[tokio::test]
async fn strong_resource_conditions_include_wildcards_lists_and_absence() {
    let f = Fixture::new("conditions", false).await;
    let path = "/admin/v0/config/resources/setting/routing";
    let response = f.request(wreq::Method::GET, path).send().await.unwrap();
    let tag = response.headers()["etag"].to_str().unwrap().to_owned();
    let original = response.json::<Value>().await.unwrap();
    assert_eq!(tag, format!("\"{}\"", original["rev"]));
    for header in ["1", "\"01\"", "\"1", "*, \"1\"", "\"1\",", ""] {
        rejected(
            f.request(wreq::Method::PATCH, path)
                .header("if-match", header)
                .json(&json!({"retry": {"request-retry": 7}}))
                .send()
                .await
                .unwrap(),
            400,
            "invalid_if_match",
        )
        .await;
    }
    rejected(
        f.request(wreq::Method::PATCH, path)
            .header("if-match", format!("W/{tag}"))
            .json(&json!({"retry": {"request-retry": 7}}))
            .send()
            .await
            .unwrap(),
        412,
        "precondition_failed",
    )
    .await;
    for method in [wreq::Method::PUT, wreq::Method::PATCH, wreq::Method::DELETE] {
        // `*` names no revision, so it conditions nothing.
        rejected(
            f.request(method.clone(), "/admin/v0/config/resources/client-key/missing")
                .header("if-match", "*")
                .json(&json!({"spec": {"key": "must-not-be-created"}}))
                .send()
                .await
                .unwrap(),
            428,
            "precondition_required",
        )
        .await;
        for condition in ["\"99999\""] {
            let body = rejected(
                f.request(method.clone(), "/admin/v0/config/resources/client-key/missing")
                    .header("if-match", condition)
                    .json(&json!({"spec": {"key": "must-not-be-created"}}))
                    .send()
                    .await
                    .unwrap(),
                412,
                "precondition_failed",
            )
            .await;
            assert_eq!(body["resource"], "client-key/missing");
        }
    }
    let response = f
        .request(wreq::Method::PATCH, path)
        .header("if-match", format!("W/{tag}, \"0\", {tag}"))
        .json(&json!({"retry": {"request-retry": 7}}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let next_tag = response.headers()["etag"].to_str().unwrap().to_owned();
    let done = response.json::<Value>().await.unwrap();
    assert_eq!(done["resource"]["spec"]["retry"]["request-retry"], 7);
    assert_eq!(next_tag, format!("\"{}\"", done["resource"]["rev"]));
    rejected(
        f.request(wreq::Method::PATCH, path)
            .header("if-match", &tag)
            .json(&json!({"retry": {"request-retry": 2}}))
            .send()
            .await
            .unwrap(),
        412,
        "precondition_failed",
    )
    .await;
    // Existence alone is not the revision a write replaces.
    rejected(
        f.request(wreq::Method::PATCH, path)
            .header("if-match", "*")
            .json(&json!({"retry": {"request-retry": 7}}))
            .send()
            .await
            .unwrap(),
        428,
        "precondition_required",
    )
    .await;
    let response = f
        .request(wreq::Method::PATCH, path)
        .header("if-match", &next_tag)
        .json(&json!({"retry": {"request-retry": 7}}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["etag"], next_tag);
    let no_op = response.json::<Value>().await.unwrap();
    assert_eq!(no_op["written"], false);
    assert_eq!(no_op["resource"], done["resource"]);
}

#[tokio::test]
async fn resource_creation_takes_only_the_absence_condition() {
    let f = Fixture::new("create-only", false).await;
    let path = "/admin/v0/config/resources/setting/routing";
    let key_path = "/admin/v0/config/resources/client-key/create-only";
    let create = || {
        f.request(wreq::Method::PUT, key_path)
            .header("if-none-match", "*")
            .json(&json!({"spec": {"key": "create-only-test-secret"}}))
    };
    assert_eq!(create().send().await.unwrap().status(), 200);
    rejected(create().send().await.unwrap(), 412, "precondition_failed").await;
    rejected(
        f.request(wreq::Method::PUT, key_path)
            .header("if-match", "*")
            .header("if-none-match", "*")
            .json(&json!({"spec": {"key": "ignored"}}))
            .send()
            .await
            .unwrap(),
        400,
        "invalid_if_none_match",
    )
    .await;
    rejected(
        f.request(wreq::Method::PATCH, path)
            .header("if-none-match", "*")
            .json(&json!({}))
            .send()
            .await
            .unwrap(),
        400,
        "invalid_if_none_match",
    )
    .await;
}

#[tokio::test]
async fn collection_replacements_require_a_concrete_precondition() {
    let f = Fixture::new("collection", false).await;
    let (_, backup) = f.export().await;
    let initial = f.head();
    for path in [
        "/admin/v0/config/import".to_owned(),
        format!("/admin/v0/config/revisions/{initial}/restore"),
    ] {
        rejected(
            f.request(wreq::Method::POST, &path).json(&backup).send().await.unwrap(),
            428,
            "precondition_required",
        )
        .await;
        rejected(
            f.request(wreq::Method::POST, &path)
                .header("if-match", "*")
                .json(&backup)
                .send()
                .await
                .unwrap(),
            428,
            "precondition_required",
        )
        .await;
        rejected(
            f.request(wreq::Method::POST, &format!("{path}?dry_run=true"))
                .header("if-match", "*")
                .json(&backup)
                .send()
                .await
                .unwrap(),
            428,
            "precondition_required",
        )
        .await;
    }
}

/// A collection exported before another client changed it.
struct StaleExport {
    tag: String,
    backup: Value,
    exported: u64,
    current: u64,
}

async fn change_after_export(f: &Fixture) -> StaleExport {
    let (tag, backup) = f.export().await;
    let exported = f.head();
    // A different client changes the owner's state after the export.
    let response = f
        .write(wreq::Method::PATCH, "/admin/v0/config/resources/setting/routing")
        .await
        .json(&json!({"retry": {"request-retry": 8}}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let current = f.head();
    assert!(current > exported);
    StaleExport {
        tag,
        backup,
        exported,
        current,
    }
}

#[tokio::test]
async fn collection_replacements_refuse_a_stale_precondition_and_change_nothing() {
    let f = Fixture::new("collection-stale", false).await;
    let StaleExport {
        tag: old_tag,
        backup,
        exported: initial,
        current,
    } = change_after_export(&f).await;
    for path in [
        "/admin/v0/config/import".to_owned(),
        "/admin/v0/config/import?dry_run=true".to_owned(),
        format!("/admin/v0/config/revisions/{initial}/restore"),
    ] {
        rejected(
            f.request(wreq::Method::POST, &path)
                .header("if-match", &old_tag)
                .json(&backup)
                .send()
                .await
                .unwrap(),
            412,
            "precondition_failed",
        )
        .await;
        assert_eq!(f.head(), current);
        assert_eq!(
            f.state
                .config_store()
                .load()
                .unwrap()
                .config
                .routing
                .retry
                .request_retry,
            8
        );
    }
    rejected(
        f.request(wreq::Method::POST, "/admin/v0/config/apply")
            .header("if-match", &old_tag)
            .json(&json!({"ops": []}))
            .send()
            .await
            .unwrap(),
        412,
        "precondition_failed",
    )
    .await;
    assert_eq!(f.head(), current);
}

#[tokio::test]
async fn collection_replacements_apply_under_the_current_precondition() {
    let f = Fixture::new("collection-current", false).await;
    let StaleExport {
        backup,
        exported: initial,
        current,
        ..
    } = change_after_export(&f).await;
    let current_tag = format!("\"{current}\"");
    let response = f
        .request(wreq::Method::POST, "/admin/v0/config/import?dry_run=true")
        .header("if-match", format!("\"0\", {current_tag}"))
        .json(&backup)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(response.headers().get("etag").is_none());
    let body = response.json::<Value>().await.unwrap();
    assert_eq!(body["dry_run"], true);
    assert_eq!(body["written"], false);
    assert_eq!(body["revision"], current);
    assert_eq!(f.head(), current);
    let response = f
        .request(
            wreq::Method::POST,
            &format!("/admin/v0/config/revisions/{initial}/restore?dry_run=true"),
        )
        .header("if-match", &current_tag)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.json::<Value>().await.unwrap()["written"], false);
    assert_eq!(f.head(), current);
    let response = f
        .request(wreq::Method::POST, "/admin/v0/config/import")
        .header("if-match", &current_tag)
        .json(&backup)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let head = response.headers()["x-ck-revision"]
        .to_str()
        .unwrap()
        .parse::<u64>()
        .unwrap();
    let body = response.json::<Value>().await.unwrap();
    assert_eq!(body["revision"], head);
    assert_eq!(head, current + 1);
    assert_eq!(f.rt.config().routing.retry.request_retry, 3);
}

#[tokio::test]
async fn an_uninitialized_collection_requires_revision_zero() {
    let f = Fixture::new("collection-backup", false).await;
    let (_, backup) = f.export().await;
    // Even an uninitialized destination requires its concrete revision 0 rather
    // than a wildcard that says nothing about the snapshot being replaced.
    // Use the existing explicit environment-secret port: clearing canonical
    // resources now correctly removes the config secret from the running view.
    let empty = Fixture::with_management_password("uninitialized", false, KEY.into()).await;
    crate::testing::database_execute(
        empty.state.config_store(),
        "DELETE FROM change; DELETE FROM resource; DELETE FROM revision;",
    )
    .unwrap();
    assert_eq!(empty.head(), 0);
    rejected(
        empty
            .request(wreq::Method::POST, "/admin/v0/config/import")
            .header("if-match", "*")
            .json(&backup)
            .send()
            .await
            .unwrap(),
        428,
        "precondition_required",
    )
    .await;
    rejected(
        empty
            .request(wreq::Method::POST, "/admin/v0/config/apply")
            .header("if-match", "*")
            .json(&json!({"ops": []}))
            .send()
            .await
            .unwrap(),
        428,
        "precondition_required",
    )
    .await;
}

#[tokio::test]
async fn query_dry_runs_do_not_write_publish_or_contact_an_upstream() {
    let f = Fixture::new("dry-run", false).await;
    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_url = format!("http://{}", upstream.local_addr().unwrap());
    let head = f.head();
    let response = f.write(wreq::Method::POST, "/admin/v0/config/apply?dry_run=true&message=query-message").await
        .json(&json!({"ops": [
            {"op": "set", "path": "routing/retry/request-retry", "value": 10},
            {"op": "put", "kind": "provider", "id": "dry-only", "spec": {"type": "claude", "base-url": upstream_url, "keys": [{"api-key": "dry-run-secret"}]}}
        ]})).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert!(response.headers().get("etag").is_none());
    let body = response.json::<Value>().await.unwrap();
    assert_eq!(body["dry_run"], true);
    assert_eq!(body["written"], false);
    assert_eq!(body["revision"], head);
    assert!(!body["changes"].as_array().unwrap().is_empty());
    assert!(!body.to_string().contains("dry-run-secret"));
    for (method, path, body) in [
        (
            wreq::Method::PUT,
            "/admin/v0/config/resources/client-key/dry-only?dry_run=true",
            json!({"spec": {"key": "dry-client-secret"}}),
        ),
        (
            wreq::Method::PATCH,
            "/admin/v0/config/resources/setting/routing?dry_run=true",
            json!({"retry": {"request-retry": 11}}),
        ),
        (
            wreq::Method::DELETE,
            "/admin/v0/config/resources/setting/routing?dry_run=true",
            json!(null),
        ),
    ] {
        let response = f.write(method, path).await.json(&body).send().await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.json::<Value>().await.unwrap()["written"], false);
    }
    assert_eq!(f.head(), head);
    assert_eq!(f.rt.config().routing.retry.request_retry, 3);
    assert_eq!(
        f.state
            .config_store()
            .load()
            .unwrap()
            .config
            .routing
            .retry
            .request_retry,
        3
    );
    let (_, stored) = f.state.config_store().snapshot().unwrap();
    assert!(!stored.iter().any(|r| r.kind == Kind::Provider && r.id == "dry-only"));
    assert!(!stored.iter().any(|r| r.kind == Kind::ClientKey && r.id == "dry-only"));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), upstream.accept())
            .await
            .is_err(),
        "a dry run contacted an upstream"
    );
}
