//! Admin authentication, error answers and request limits.

use super::*;

#[tokio::test]
async fn admin_auth_failures_use_the_admin_error_contract_and_expose_revisions() {
    let f = Fixture::new("auth-contract", false).await;
    for (key, status) in [(None, 401), (Some("wrong"), 401)] {
        let mut request = f.client.get(format!("{}/admin/v0/config/effective", f.base));
        if let Some(key) = key {
            request = request.bearer_auth(key);
        }
        let response = request.send().await.unwrap();
        assert!(response.headers().contains_key("x-ck-published-revision"));
        for name in ["x-ck-revision", "x-ck-published-revision"] {
            assert!(
                response
                    .headers()
                    .get_all("access-control-expose-headers")
                    .iter()
                    .any(|field| {
                        field
                            .to_str()
                            .unwrap()
                            .split(',')
                            .any(|value| value.trim().eq_ignore_ascii_case(name))
                    })
            );
        }
        rejected(response, status, "unauthorized").await;
    }
    let response = f
        .request(wreq::Method::GET, "/admin/v0/config/effective")
        .header("x-forwarded-for", "203.0.113.5")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let remote = Fixture::new("remote-auth-contract", true).await;
    rejected(
        remote
            .request(wreq::Method::GET, "/admin/v0/config/effective")
            .header("x-forwarded-for", "203.0.113.5")
            .send()
            .await
            .unwrap(),
        403,
        "forbidden",
    )
    .await;
}

const PARSER_SECRET: &str = "parser-secret-must-not-be-serialized";

#[tokio::test]
async fn resource_errors_name_the_resource_and_location_without_echoing_the_value() {
    let f = Fixture::new("safe-errors", false).await;
    let response = rejected(
        f.write(wreq::Method::PUT, "/admin/v0/config/resources/setting/server")
            .await
            .json(&json!({"spec": {"port": PARSER_SECRET}}))
            .send()
            .await
            .unwrap(),
        422,
        "invalid_config",
    )
    .await;
    assert!(!response.to_string().contains(PARSER_SECRET));
    assert_eq!(response["resource"], "setting/server");
    let response = rejected(
        f.write(wreq::Method::PUT, "/admin/v0/config/resources/provider/missing-secret")
            .await
            .json(&json!({"spec": {"type": "claude", "keys": [{"api-key": "$secret"}]}}))
            .send()
            .await
            .unwrap(),
        422,
        "secret_destination_changed",
    )
    .await;
    assert_eq!(response["resource"], "provider/missing-secret");
    // A new provider cannot bind an absent secret to a newly specified destination.
    assert_eq!(response["pointer"], "/keys/0/api-key");
    assert_eq!(response["pointers"], json!(["/keys/0/api-key"]));
    let response = rejected(
        f.write(
            wreq::Method::PUT,
            "/admin/v0/config/resources/client-key/missing-secret",
        )
        .await
        .json(&json!({"spec": {"key": "$secret"}}))
        .send()
        .await
        .unwrap(),
        422,
        "invalid_config",
    )
    .await;
    assert_eq!(response["resource"], "client-key/missing-secret");
    assert_eq!(response["pointer"], "/key");
}

#[tokio::test]
async fn changed_destination_errors_point_at_every_bound_secret_without_echoing_it() {
    let f = Fixture::new("safe-destination-errors", false).await;
    let response = f.write(wreq::Method::PUT, "/admin/v0/config/resources/provider/destination-bound")
        .await
        .json(&json!({"spec": {"type": "claude", "base-url": "http://127.0.0.1:1",
            "headers": {"Authorization": "destination-header-secret"}, "keys": [{"api-key": "destination-key-secret"}]}}))
        .send().await.unwrap();
    assert_eq!(response.status(), 200);
    let mut candidate = response.json::<Value>().await.unwrap()["resource"]["spec"].clone();
    candidate["base-url"] = "http://127.0.0.1:2".into();
    let response = rejected(
        f.write(
            wreq::Method::PUT,
            "/admin/v0/config/resources/provider/destination-bound",
        )
        .await
        .json(&json!({"spec": candidate}))
        .send()
        .await
        .unwrap(),
        422,
        "secret_destination_changed",
    )
    .await;
    assert_eq!(response["resource"], "provider/destination-bound");
    let pointers = response["pointers"].as_array().unwrap();
    assert!(pointers.contains(&json!("/keys/0/api-key")));
    assert!(pointers.contains(&json!("/headers/Authorization")));
    assert!(pointers.contains(&response["pointer"]));
    assert!(!response.to_string().contains("destination-header-secret"));
    assert!(!response.to_string().contains("destination-key-secret"));
}

#[tokio::test]
async fn request_errors_never_echo_the_rejected_input() {
    let f = Fixture::new("safe-request-errors", false).await;
    let (tag, _) = f.export().await;
    let response = rejected(
        f.request(wreq::Method::POST, "/admin/v0/config/import")
            .header("if-match", &tag)
            .header("content-type", "application/yaml")
            .body(format!("server:\n  port: '{PARSER_SECRET}'\n"))
            .send()
            .await
            .unwrap(),
        422,
        "invalid_config",
    )
    .await;
    assert!(!response.to_string().contains(PARSER_SECRET));
    let response = rejected(
        f.write(wreq::Method::POST, "/admin/v0/config/apply")
            .await
            .json(&json!({"ops": [], "do-not-echo-this-secret": PARSER_SECRET}))
            .send()
            .await
            .unwrap(),
        400,
        "invalid_body",
    )
    .await;
    assert!(!response.to_string().contains(PARSER_SECRET));
    rejected(
        f.write(wreq::Method::POST, "/admin/v0/config/apply?dry_run=not-a-bool")
            .await
            .json(&json!({"ops": []}))
            .send()
            .await
            .unwrap(),
        400,
        "invalid_query",
    )
    .await;
    rejected(
        f.request(wreq::Method::GET, "/admin/v0/config/revisions/not-a-number")
            .send()
            .await
            .unwrap(),
        400,
        "invalid_path",
    )
    .await;
}

#[tokio::test]
async fn store_failures_never_echo_the_database_message() {
    let f = Fixture::new("safe-store-errors", false).await;
    let head = f.head();
    let _blocked = crate::testing::block_checkpoint_install(f.state.config_store());
    let response = rejected(
        f.write(wreq::Method::PATCH, "/admin/v0/config/resources/setting/routing")
            .await
            .json(&json!({"retry": {"request-retry": 9}}))
            .send()
            .await
            .unwrap(),
        500,
        "store_failed",
    )
    .await;
    assert_eq!(response["detail"], "the config store could not complete the request");
    assert!(!response.to_string().contains(f.dir.to_str().unwrap()));
    assert_eq!(f.head(), head);
}

#[tokio::test]
async fn body_limit_is_authenticated_bounded_and_applies_to_chunked_http() {
    let f = Fixture::new("body-bound", false).await;
    for (authorization, status, code) in [
        ("".to_owned(), 401, "missing management key"),
        (format!("Authorization: Bearer {KEY}\r\n"), 413, "body_too_large"),
    ] {
        // No body is sent: authentication and declared-length rejection must not wait
        // for even the first byte of an oversized, attacker-controlled body.
        let response = raw_http(&f.base, &format!(
            "POST /admin/v0/config/apply HTTP/1.1\r\nHost: localhost\r\nIf-Match: \"1\"\r\n{authorization}Content-Length: {}\r\nConnection: close\r\n\r\n", BODY_LIMIT + 1
        )).await;
        assert!(response.starts_with(&format!("HTTP/1.1 {status}")), "{response}");
        assert!(response.contains(code), "{response}");
    }
    let chunk = bytes::Bytes::from(vec![b' '; 64 * 1024]);
    let chunks = futures_util::stream::iter((0..257).map(move |_| Ok::<_, std::io::Error>(chunk.clone())));
    rejected(
        f.request(wreq::Method::POST, "/admin/v0/config/apply")
            .header("if-match", "\"1\"")
            .body(wreq::Body::wrap_stream(chunks))
            .send()
            .await
            .unwrap(),
        413,
        "body_too_large",
    )
    .await;
    assert_eq!(f.head(), 1);
}

#[tokio::test]
async fn trusted_proxy_policy_uses_the_real_http_peer() {
    let f = Fixture::new("trust-and-logging", true).await;
    let path = "/admin/v0/config/effective";
    assert_eq!(f.request(wreq::Method::GET, path).send().await.unwrap().status(), 200);
    let forbidden = f
        .request(wreq::Method::GET, path)
        .header("x-forwarded-for", "203.0.113.44")
        .header("x-real-ip", "127.0.0.1")
        .send()
        .await
        .unwrap();
    assert_eq!(
        forbidden.status(),
        403,
        "a trusted proxy's remote client must not inherit loopback privileges"
    );
}
