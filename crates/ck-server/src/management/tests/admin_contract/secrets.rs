//! Which reads mask secrets and which reveal them.

use super::*;

#[tokio::test]
async fn ordinary_http_reads_and_write_responses_mask_every_secret() {
    let f = Fixture::new("masked", false).await;
    let secrets = [
        "provider-http-secret",
        "header-http-secret",
        "proxy-http-secret",
        "patched-http-secret",
        "relay-http-secret",
    ];
    for (path, body) in [(
        "/admin/v0/config/resources/provider/main",
        json!({"spec": {"type": "claude", "base-url": "http://127.0.0.1:1", "headers": {"Authorization": secrets[1]}, "proxy-url": format!("http://user:{}@127.0.0.1:1", secrets[2]), "keys": [{"api-key": secrets[0]}]}}),
    )] {
        let response = f.write(wreq::Method::PUT, path).await.json(&body).send().await.unwrap();
        assert_eq!(response.status(), 200);
        let text = response.text().await.unwrap();
        for secret in secrets {
            assert!(!text.contains(secret));
        }
    }
    for (method, path, body, secret) in [
        (
            wreq::Method::PUT,
            "/admin/v0/config/resources/setting/oauth",
            json!({"spec": {"providers": {"aistudio": {"relay-keys": [secrets[4]]}}}}),
            secrets[4],
        ),
        (
            wreq::Method::PATCH,
            "/admin/v0/config/resources/setting/oauth",
            json!({"providers": {"aistudio": {"relay-keys": [secrets[4], secrets[3]]}}}),
            secrets[3],
        ),
    ] {
        let response = f.write(method, path).await.json(&body).send().await.unwrap();
        assert_eq!(response.status(), 200, "{path}");
        assert!(!response.text().await.unwrap().contains(secret), "{path}");
    }
    let head = f.head();
    for path in [
        "/admin/v0/config/resources/provider".to_owned(),
        "/admin/v0/config/resources/provider/main".to_owned(),
        "/admin/v0/config/resources/client-key".to_owned(),
        "/admin/v0/config/resources/setting".to_owned(),
        "/admin/v0/config/effective".to_owned(),
        "/admin/v0/config/export".to_owned(),
        format!("/admin/v0/config/revisions/{head}"),
    ] {
        let response = f.request(wreq::Method::GET, &path).send().await.unwrap();
        assert_eq!(response.status(), 200, "{path}");
        let text = response.text().await.unwrap();
        for secret in secrets.into_iter().chain(["client-http-test-secret", KEY]) {
            assert!(!text.contains(secret), "{path} leaked a secret");
        }
        assert!(!text.contains("$2b$"), "{path} leaked the management hash");
        assert!(!text.contains("$2a$"), "{path} leaked the management hash");
    }
    let response = f
        .request(wreq::Method::GET, "/admin/v0/config/export?include_secrets=true")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    for secret in secrets.into_iter().chain(["client-http-test-secret"]) {
        assert!(text.contains(secret));
    }
}

#[tokio::test]
async fn one_resource_can_be_read_with_its_secrets_without_the_full_export() {
    let f = Fixture::new("resource-secret", false).await;
    let proxy = "http://user:resource-proxy-secret@127.0.0.1:1";
    let response = f
        .write(wreq::Method::PUT, "/admin/v0/config/resources/setting/requests")
        .await
        .json(&json!({"spec": {"proxy-url": proxy}}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let response = f
        .write(
            wreq::Method::PUT,
            "/admin/v0/config/resources/setting/artificial-analysis",
        )
        .await
        .json(&json!({"spec": {"api-key": "unrelated-resource-secret"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let read = |query: &'static str| {
        f.request(
            wreq::Method::GET,
            &format!("/admin/v0/config/resources/setting/requests{query}"),
        )
        .send()
    };
    let masked = read("").await.unwrap();
    assert_eq!(masked.status(), 200);
    let masked: Value = masked.json().await.unwrap();
    assert_eq!(masked["spec"]["proxy-url"], "http://user:$secret@127.0.0.1:1");
    let revealed = read("?include_secrets=true").await.unwrap();
    assert_eq!(revealed.status(), 200);
    assert_eq!(revealed.headers().get("cache-control").unwrap(), "no-store");
    let etag = revealed.headers().get("etag").cloned().unwrap();
    let text = revealed.text().await.unwrap();
    assert!(
        !text.contains("unrelated-resource-secret"),
        "only the named resource is revealed"
    );
    let revealed: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(revealed["spec"]["proxy-url"], proxy);
    assert_eq!(revealed["kind"], "setting");
    assert_eq!(revealed["id"], "requests");
    // The revealed read keeps the resource's own revision tag for conditional writes.
    let masked_tag = read("").await.unwrap().headers().get("etag").cloned().unwrap();
    assert_eq!(etag, masked_tag);
    rejected(read("?include_secrets=maybe").await.unwrap(), 400, "invalid_query").await;
    let anonymous = wreq::Client::new()
        .get(format!(
            "{}/admin/v0/config/resources/setting/requests?include_secrets=true",
            f.base
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), 401);
    assert!(!anonymous.text().await.unwrap().contains("resource-proxy-secret"));
}

#[tokio::test]
async fn effective_config_indexes_match_live_credentials_before_secrets_are_hidden() {
    let f = Fixture::new("effective-indexes", false).await;
    let response = f.write(wreq::Method::POST, "/admin/v0/config/apply").await.json(&json!({"ops": [
        {"op": "put", "kind": "provider", "id": "gemini-index", "spec": {
            "type": "gemini", "base-url": "http://127.0.0.1:1", "headers": {"Authorization": "gemini-header-secret"},
            "keys": [{"api-key": "gemini-index-secret"}]
        }},
        {"op": "put", "kind": "provider", "id": "meta-index", "spec": {
            "type": "meta", "base-url": "http://127.0.0.1:1",
            "keys": [{"api-key": "dca:skipped-index-secret"}, {"api-key": "meta-index-secret"}]
        }}
    ]})).send().await.unwrap();
    assert_eq!(response.status(), 200);
    let credentials = f.rt.store().snapshot();
    let index = |provider: &str| {
        let matches: Vec<_> = credentials.iter().filter(|c| c.provider == provider).collect();
        assert_eq!(
            matches.len(),
            1,
            "the fixture must synthesize one {provider} credential"
        );
        let index = ck_provider::credentials::auth_index(matches[0]);
        assert!(!index.is_empty());
        index
    };
    let response = f
        .request(wreq::Method::GET, "/admin/v0/config/effective")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let effective = response.json::<Value>().await.unwrap();
    assert_eq!(
        effective["api-keys"]["gemini"][0]["keys"][0]["auth_index"],
        index("gemini")
    );
    let meta = effective["api-keys"]["meta"][0]["keys"].as_array().unwrap();
    assert!(
        meta[0].get("auth_index").is_none(),
        "the skipped dca: key must not steal the normal key's index"
    );
    assert_eq!(meta[1]["auth_index"], index("meta"));
    for key in effective["api-keys"]["gemini"][0]["keys"]
        .as_array()
        .unwrap()
        .iter()
        .chain(meta)
    {
        assert_eq!(key["api-key"], "$secret");
    }
    for secret in [
        "gemini-index-secret",
        "gemini-header-secret",
        "dca:skipped-index-secret",
        "meta-index-secret",
    ] {
        assert!(!effective.to_string().contains(secret));
    }
}
