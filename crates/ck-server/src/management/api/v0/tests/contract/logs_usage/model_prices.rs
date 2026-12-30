use super::*;

const MODEL_PRICES: &str = "/admin/v0/model-prices";

const PRICE_CONFIG: &str = "model-prices: [{match: 'wire-*', input: 1.5, output: 4}]
api-keys:
  openai-compatibility:
    - name: acme
      base-url: http://127.0.0.1:9/v1
      keys: [{api-key: fixture-a}, {api-key: fixture-b}]
      models: [{name: wire-model, alias: client-model}]
      prices: {multiplier: 2, models: [{match: wire-model, output: 0}]}
    - name: acme
      base-url: http://127.0.0.1:9/other
      keys: []
      models: [{name: wire-model, alias: other-model}]
";

pub(super) fn model_prices() -> BoxFuture<'static, Served> {
    let options = Options {
        management_password: Some(KEY.to_owned()),
        ..Options::default()
    };
    async move { served_with(PRICE_CONFIG, options, |_| {}) }.boxed()
}

#[tokio::test]
async fn model_prices_show_effective_rates_for_each_key_group_and_page() {
    let server = model_prices().await;
    let first = json_of(&server, Method::GET, &format!("{MODEL_PRICES}?limit=1"), 200).await;
    assert_eq!(first["list"]["source"], "built_in");
    assert_eq!(first["list"]["updated_at"], Value::Null);
    assert_eq!(
        first["models"],
        json!([{
            "provider": "openai-compatible-acme", "key_group": "acme", "model": "wire-model",
            "price": {"input": "3", "output": "0", "cache_read": "3", "cache_write": "3"},
            "origin": "key_group", "default": null, "multiplier": "2"
        }])
    );
    let next = first["links"][0]["href"].as_str().unwrap();
    let second = json_of(&server, Method::GET, &format!("/admin/v0/{next}"), 200).await;
    assert_eq!(second["models"][0]["key_group"], "openai-compatibility-1");
    assert_eq!(second["models"][0]["origin"], "model");
    assert_eq!(second["models"][0]["price"]["output"], "4");
    assert_eq!(second["models"].as_array().unwrap().len(), 1);
    assert_eq!(second["links"], json!([]));
}

#[tokio::test]
async fn model_prices_reject_invalid_paging_queries() {
    let server = model_prices().await;
    for query in ["limit=0", "marker=missing", "limit=1&limit=2", "Limit=1"] {
        let body = json_of(&server, Method::GET, &format!("{MODEL_PRICES}?{query}"), 400).await;
        assert_eq!(body["errors"][0]["code"], "invalid_query", "{query}");
    }
}

#[tokio::test]
async fn official_image_rate_is_reported_until_the_refreshed_list_has_a_rate() {
    use crate::observability::model_prices::PriceList;
    use ck_model_catalog::catalog_sources::{PriceRefresh, fetch_prices};

    let server = served_with(
        "api-keys: {codex: [{base-url: 'http://127.0.0.1:9/v1', keys: [{api-key: fixture}], models: [{name: openai/gpt-image-2.6-flare}]}]}",
        Options {
            management_password: Some(KEY.to_owned()),
            ..Options::default()
        },
        |_| {},
    );
    let body = json_of(&server, Method::GET, MODEL_PRICES, 200).await;
    let row = &body["models"][0];
    assert_eq!(row["model"], "openai/gpt-image-2.6-flare");
    assert_eq!(row["origin"], "built_in");
    assert_eq!(
        row["default"],
        json!({"input":"5", "output":"30", "cache_read":"1.25", "cache_write":null})
    );
    assert_eq!(
        row["price"],
        json!({"input":"5", "output":"30", "cache_read":"1.25", "cache_write":"5"})
    );

    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        file.path(),
        r#"{"openai":{"models":{"gpt-image-2.6-flare":{"cost":{"input":6,"output":32}}}}}"#,
    )
    .unwrap();
    let source = file.path().to_str().unwrap();
    let PriceRefresh::Updated { prices, .. } = fetch_prices(source, None, "").await.unwrap() else {
        panic!("expected a new price list");
    };
    *server.state.rt.costs.list.write().unwrap() = PriceList::refreshed(prices, source, chrono::Utc::now());
    let body = json_of(&server, Method::GET, MODEL_PRICES, 200).await;
    let row = &body["models"][0];
    assert_eq!(row["origin"], "list");
    assert_eq!(
        row["default"],
        json!({"input":"6", "output":"32", "cache_read":null, "cache_write":null})
    );
}

#[tokio::test]
async fn model_prices_distinguish_list_rates_from_effective_fallbacks() {
    use crate::observability::model_prices::PriceList;
    use ck_model_catalog::catalog_sources::{PriceRefresh, fetch_prices};

    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        file.path(),
        r#"{"fixture":{"models":{"wire-model":{"canonical_model_id":"fixture/wire-model","cost":{"input":2,"cache_write":2}}}}}"#,
    )
    .unwrap();
    let source = file.path().to_str().unwrap();
    let PriceRefresh::Updated { prices, .. } = fetch_prices(source, None, "").await.unwrap() else {
        panic!("expected a new price list");
    };
    let server = model_prices().await;
    let at = "2026-01-03T02:30:00-05:00"
        .parse::<chrono::DateTime<chrono::Utc>>()
        .unwrap();
    *server.state.rt.costs.list.write().unwrap() = PriceList::refreshed(prices, source, at);
    let body = json_of(&server, Method::GET, MODEL_PRICES, 200).await;
    assert_eq!(body["list"]["as_of"], "2026-01-03");
    assert_eq!(body["list"]["updated_at"], "2026-01-03T07:30:00Z");
    let row = &body["models"][0];
    assert_eq!(
        row["default"],
        json!({"input":"2", "output":null, "cache_read":null, "cache_write":"2"})
    );
    assert_eq!(
        row["price"],
        json!({"input":"3", "output":"0", "cache_read":"3", "cache_write":"4"})
    );
    let api: Value = serde_json::from_str(&document()).unwrap();
    let schema = &api["paths"][MODEL_PRICES]["get"]["responses"]["200"]["content"]["application/json"]["schema"];
    assert_eq!(unfit(&api, schema, &body), None);
}

#[tokio::test]
async fn model_prices_round_trip_on_the_key_group_resource_and_report_the_invalid_member() {
    let server = model_prices().await;
    let path = "/admin/v0/config/resources/provider/acme";
    let (status, headers, body) = server.call(Method::GET, path, Some(KEY)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["spec"]["prices"]["multiplier"],
        2
    );
    let patch = |body: &'static str| {
        server.app.clone().oneshot(
            Request::builder()
                .method(Method::PATCH)
                .uri(path)
                .header("host", "localhost")
                .header(header::AUTHORIZATION, format!("Bearer {KEY}"))
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::IF_MATCH, headers[header::ETAG].clone())
                .extension(ConnectInfo(SocketAddr::from((Ipv4Addr::LOCALHOST, 1))))
                .body(Body::from(body))
                .unwrap(),
        )
    };
    let refused = patch(r#"{"prices":{"multiplier":1001}}"#).await.unwrap();
    assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = axum::body::to_bytes(refused.into_body(), 4096).await.unwrap();
    let error: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(error["errors"][0]["resource"], "provider/acme");
    assert_eq!(error["errors"][0]["pointer"], "/prices/multiplier");
    let refused = patch(r#"{"prices":{"models":[{"match":"wire-model","Input":0}]}}"#)
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = axum::body::to_bytes(refused.into_body(), 4096).await.unwrap();
    let error: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(error["errors"][0]["resource"], "provider/acme");
    assert_eq!(error["errors"][0]["pointer"], "/prices/models/0/Input");
    let accepted = patch(r#"{"prices":{"multiplier":3}}"#).await.unwrap();
    assert_eq!(accepted.status(), StatusCode::OK);
    let after = json_of(&server, Method::GET, MODEL_PRICES, 200).await;
    assert_eq!(after["models"][0]["multiplier"], "3");
    assert_eq!(after["models"][0]["price"]["input"], "4.5");
    assert_eq!(after["models"][0]["price"]["output"], "0");
}
