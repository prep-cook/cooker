use std::net::SocketAddr;
use std::time::{Duration, Instant};

use ck_provider::credential::Credential;
use serde_json::{Value, json};

use super::serving;
use super::stream_upstream::{Reply, StreamUpstream};
use crate::Runtime;

const ID: &str = "grok-4.6";
const ALIAS: &str = "grok-4.6-latest";
const DIRECTORY: &str = r#"{"data":[
    {"id":"grok-4.6","aliases":["grok-4.6-latest","real-id","chosen"]},
    {"id":"grok-excluded","aliases":["grok-excluded-latest"]}
]}"#;

fn login(rt: &Runtime, name: &str, up: &StreamUpstream, priority: i64) -> Credential {
    let dir = &rt.config().auth_dir;
    let path = dir.join(format!("{name}-{}.json", uuid::Uuid::new_v4()));
    let doc = json!({"type":"xai", "base_url":up.url(), "access_token":name, "account_id":name,
        "expired":"2099-01-01T00:00:00Z", "auth_kind":"oauth", "priority":priority});
    ck_provider::credentials::from_document(dir, &path, doc.as_object().unwrap().clone())
        .unwrap()
        .unwrap()
}

async fn until(done: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

fn completed(model: &str) -> Reply {
    let created = json!({"type":"response.created","response":{"id":"r","model":model,
        "status":"in_progress","output":[]}});
    let completed = json!({"type":"response.completed","response":{"id":"r","object":"response",
        "model":model,"status":"completed","output":[],
        "usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}}});
    Reply::sse(format!("data: {created}\n\ndata: {completed}\n\n"))
}

async fn post(addr: SocketAddr, key: &str, path: &str, input: Value) -> (u16, Value) {
    let response = wreq::Client::new()
        .post(format!("http://{addr}{path}"))
        .bearer_auth(key)
        .json(&input)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    (status, response.json().await.unwrap())
}

async fn respond(addr: SocketAddr, key: &str, model: &str) -> (u16, Value) {
    post(addr, key, "/v1/responses", json!({"model":model,"input":"hi"})).await
}

#[tokio::test]
async fn xai_aliases_route_by_id_without_appearing_in_lists() {
    let a = StreamUpstream::start([
        Reply::json(DIRECTORY),
        completed(ID),
        Reply::status(429, "application/json", r#"{"error":"rate limited"}"#).header("retry-after", "120"),
    ])
    .await;
    let b = StreamUpstream::start([
        Reply::json(r#"{"data":[{"id":"real-id"},{"id":"operator-wire"}]}"#),
        completed("real-id"),
        completed("operator-wire"),
    ])
    .await;
    let (rt, addr, server) = serving(
        "access: {api-keys: [demo-key, {key: id-key, models: [grok-4.6], limit: {usd: 1, reset: never}}, {key: alias-key, models: [grok-4.6-latest]}]}
model-prices: [{match: grok-4.6, input: 1, output: 1}, {match: grok-4.6-latest, input: 4, output: 4}]
oauth:
  excluded-models: {xai: [grok-excluded]}
  model-alias: {xai: [{name: operator-wire, alias: chosen}]}
routing: {retry: {max-retries: 0, max-retry-interval: 0}}",
    )
    .await;
    let primary = login(&rt, "primary", &a, 10);
    let primary_id = primary.id.clone();
    let secondary = login(&rt, "secondary", &b, 0);
    rt.store().reconcile(vec![primary, secondary]);
    rt.start_capability_probes();
    until(|| rt.registry().discovered_alias(ALIAS) == Some(ID) && !rt.registry().providers("chosen").is_empty()).await;

    let (status, answer) = respond(addr, "id-key", ALIAS).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["model"], ID);
    assert_eq!(rt.control.quota().standing("key-2").unwrap().used, 2_000);
    assert_eq!(respond(addr, "alias-key", ALIAS).await.0, 403);
    assert_eq!(respond(addr, "demo-key", "grok-excluded-latest").await.0, 404);
    for (requested, wire) in [("real-id", "real-id"), ("chosen", "operator-wire")] {
        let (status, answer) = respond(addr, "demo-key", requested).await;
        assert_eq!(status, 200, "{answer}");
        assert_eq!(answer["model"], wire);
    }
    let listed = wreq::Client::new()
        .get(format!("http://{addr}/v1/models"))
        .bearer_auth("demo-key")
        .send()
        .await
        .unwrap();
    assert_eq!(listed.status(), 200);
    let listed: Value = listed.json().await.unwrap();
    let ids: Vec<_> = listed["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert!(ids.contains(&ID) && ids.contains(&"real-id") && ids.contains(&"chosen"));
    assert!(!ids.contains(&ALIAS) && !ids.contains(&"grok-excluded-latest"));
    assert!(!rt.registry().client_models(&primary_id).any(|id| id == ALIAS));

    assert_eq!(respond(addr, "demo-key", ALIAS).await.0, 429);
    let cooldown = rt.control.selector().upstream();
    assert!(cooldown.wait(&primary_id, ID, Instant::now()).is_some());
    assert!(cooldown.wait(&primary_id, ALIAS, Instant::now()).is_none());
    assert_eq!(respond(addr, "demo-key", ID).await.0, 429);
    for (up, wires) in [(&a, [ID, ID]), (&b, ["real-id", "operator-wire"])] {
        let requests = up.captured();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].path, "/models");
        for (request, wire) in requests[1..].iter().zip(wires) {
            assert_eq!(request.path, "/responses");
            assert_eq!(serde_json::from_slice::<Value>(&request.body).unwrap()["model"], wire);
        }
    }
    server.abort();
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn xai_image_alias_obeys_the_canonical_models_route() {
    const IMAGE: &str = "grok-imagine-image";
    const NAME: &str = "grok-imagine-image-2026-03-02";
    let up = StreamUpstream::start([
        Reply::json(r#"{"data":[{"id":"grok-imagine-image","aliases":["grok-imagine-image-2026-03-02"]}]}"#),
        Reply::json(r#"{"data":[{"b64_json":"AAEC"}]}"#),
    ])
    .await;
    let (rt, addr, server) = serving("access: {api-keys: [{key: demo-key, models: [grok-imagine-image]}]}").await;
    rt.store().reconcile(vec![login(&rt, "image", &up, 0)]);
    rt.start_capability_probes();
    until(|| rt.registry().discovered_alias(NAME) == Some(IMAGE)).await;
    let (status, answer) = respond(addr, "demo-key", NAME).await;
    assert_eq!(status, 400, "{answer}");
    let (status, answer) = post(
        addr,
        "demo-key",
        "/v1/images/generations",
        json!({"model":NAME,"prompt":"a cat"}),
    )
    .await;
    assert_eq!(status, 200, "{answer}");
    let sent = up.captured();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[1].path, "/images/generations");
    assert_eq!(serde_json::from_slice::<Value>(&sent[1].body).unwrap()["model"], IMAGE);
    server.abort();
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn xai_video_alias_uses_the_canonical_id_on_both_create_routes() {
    const ID: &str = "grok-imagine-video-1.5";
    const NAME: &str = "grok-imagine-video-1.5-preview";
    let up = StreamUpstream::start([
        Reply::json(r#"{"data":[{"id":"grok-imagine-video-1.5","aliases":["grok-imagine-video-1.5-preview"]}]}"#),
        Reply::json(r#"{"request_id":"mock-openai"}"#),
        Reply::json(r#"{"request_id":"mock-native"}"#),
    ])
    .await;
    let (rt, addr, server) = serving("access: {api-keys: [{key: demo-key, models: [grok-imagine-video-1.5]}]}").await;
    rt.store().reconcile(vec![login(&rt, "video", &up, 0)]);
    rt.start_capability_probes();
    until(|| rt.registry().discovered_alias(NAME) == Some(ID)).await;
    for path in ["/v1/videos", "/v1/videos/generations"] {
        let (status, answer) = post(addr, "demo-key", path, json!({"model":NAME,"prompt":"a cat"})).await;
        assert_eq!(status, 200, "{path}: {answer}");
    }
    let sent = up.captured();
    assert_eq!(sent.len(), 3);
    for request in &sent[1..] {
        assert_eq!(request.path, "/videos/generations");
        assert_eq!(serde_json::from_slice::<Value>(&request.body).unwrap()["model"], ID);
    }
    server.abort();
    rt.finish_shutdown().await.unwrap();
}
