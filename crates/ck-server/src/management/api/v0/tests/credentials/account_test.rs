//! Charged account tests through the authenticated router, with only loopback upstreams.

use super::*;
use crate::flow::{Reply, StreamUpstream};
use std::time::Duration;

const OK: &str = r#"{"id":"reply","object":"chat.completion","model":"small","choices":[{"index":0,"message":{"role":"assistant","content":"Hi"},"finish_reason":"length"}],"usage":{"prompt_tokens":4,"completion_tokens":1,"total_tokens":5}}"#;
pub(crate) const GOOGLE_OK: &str =
    r#"{"response":{"candidates":[{"content":{"role":"model","parts":[{"text":"Hi"}]},"finishReason":"STOP"}]}}"#;
pub(crate) const TEST: &str = "/admin/v0/credentials/a.json/test";
pub(crate) const MODEL: &str = r#"{"model":"gemini-3-flash"}"#;
const LINK: &str = "https://accounts.google.com/check?test=123";

pub(crate) fn google(base: &str, disabled: bool) -> Served {
    let login = json!({"type":"antigravity", "access_token":"fake-access", "project_id":"p", "disabled":disabled,
        "expired":"2099-01-01T00:00:00Z", "base_url":base});
    with(KEY, &[("a.json", &login.to_string())])
}

fn proxied(proxy: &StreamUpstream) -> (Served, String, String) {
    proxied_models(
        proxy,
        "{name: big}, {name: picture, output-modalities: [image]}, {name: small, alias: cheap, thinking: {levels: [high, low]}}",
    )
}

fn proxied_models(proxy: &StreamUpstream, models: &str) -> (Served, String, String) {
    let cfg = format!(
        r#"config-version: 8
observability: {{usage: {{usage-statistics-enabled: true}}}}
access: {{api-keys: [{{key: fake-client, limit: {{tokens: 100, reset: never}}}}]}}
model-prices: [{{match: big, input: 2, output: 3}}, {{match: small, input: 1, output: 2}}, {{match: picture, input: 0, output: 0}}, {{match: grok-tts, input: 0, output: 0}}]
api-keys:
  openai-compatibility:
    - name: fixture
      base-url: 'http://127.0.0.1:1/v1'
      headers: {{x-fixture: custom}}
      keys: [{{api-key: fixture-key, proxy-url: '{}'}}, {{api-key: other-key, proxy-url: '{}'}}]
      models: [{models}]
"#,
        proxy.url(),
        proxy.url()
    );
    let server = served_with(
        &cfg,
        Options {
            management_password: Some(KEY.into()),
            ..Default::default()
        },
        |_| {},
    );
    let id = server
        .state
        .rt
        .store()
        .snapshot()
        .iter()
        .find(|c| c.attributes["api_key"] == "fixture-key")
        .unwrap()
        .id
        .clone();
    let path = format!("/admin/v0/credentials/{}/test", id.replace('/', "%2F"));
    (server, id, path)
}

async fn test(server: &Served, path: &str, body: &str) -> Value {
    let (status, _, answer) = send(server, ("POST", path), &[], body).await;
    assert_eq!(status, 200, "{answer}");
    answer
}

#[tokio::test]
async fn one_proxied_request_charges_usage_without_a_client_key() {
    let up = StreamUpstream::start([Reply::json(OK)]).await;
    let (server, id, path) = proxied(&up);
    let rt = &server.state.rt;
    let before = rt.control.quota().revisions().live;
    let answer = test(&server, &path, "").await;
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(answer["model"], "cheap");
    assert_eq!(answer["status"], 200);
    assert_eq!(answer["error"], Value::Null);
    assert_eq!(up.requests(), 1);
    let sent = &up.captured()[0];
    assert_eq!(sent.path, "http://127.0.0.1:1/v1/chat/completions");
    assert_eq!(sent.header("authorization"), Some("Bearer fixture-key"));
    assert_eq!(sent.header("x-fixture"), Some("custom"));
    let body: Value = serde_json::from_slice(&sent.body).unwrap();
    assert_eq!(body["model"], "small");
    assert_eq!(body["max_tokens"], 1, "{body}");
    assert_eq!(body["store"], false, "{body}");
    assert_eq!(body["reasoning_effort"], "low", "{body}");
    assert_eq!(rt.store().activity(&id).success, 1);
    assert_eq!(rt.control.quota().revisions().live, before);
    let records = rt.usage_queue().pop_oldest(10);
    assert_eq!(records.len(), 1);
    let record: Value = serde_json::from_slice(&records[0]).unwrap();
    assert_eq!(record["api_key"], "");
    assert_eq!(record["tokens"]["total_tokens"], 5);
    let (status, _, costs) = send(&server, ("GET", "/admin/v0/usage/costs?group=client_key"), &[], "").await;
    assert_eq!(status, 200);
    let row = &costs["rows"][0];
    assert_eq!(row["value"], "", "{costs}");
    assert_eq!(row["cost_usd"], "0.000006000");
    assert!(rt.control.selector().affinity_is_empty());
}

#[tokio::test]
async fn refusal_is_final_and_success_restores_only_the_tested_model() {
    let denied = Reply::status(
        429,
        "application/json",
        r#"{"error":{"message":"try later; fixture-key; Bearer fake-secret"}}"#,
    );
    let up = StreamUpstream::start([denied.clone(), denied, Reply::json(OK)]).await;
    let (server, id, path) = proxied(&up);
    for model in ["big", "cheap"] {
        let answer = test(&server, &path, &json!({"model":model}).to_string()).await;
        assert_eq!(answer["ok"], false, "{answer}");
        assert_eq!(answer["status"], 429, "{answer}");
        assert!(answer["error"]["message"].as_str().unwrap().contains("try later"));
        assert!(!answer.to_string().contains("fake-secret"));
        assert!(!answer.to_string().contains("fixture-key"));
    }
    let rt = &server.state.rt;
    assert_eq!(rt.cooldowns(&id).len(), 2);
    assert_eq!(test(&server, &path, "{}").await["ok"], true);
    let remaining = rt.cooldowns(&id);
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].model, "big");
    assert_eq!(up.requests(), 3);
    assert_eq!(rt.store().activity(&id).failed, 2);
}

#[tokio::test]
async fn disabled_rejected_and_unknown_model_do_not_send() {
    let up = StreamUpstream::start([]).await;
    let off = google(&up.url(), true);
    assert_eq!(send(&off, ("POST", TEST), &[], "").await.0, 409);
    let server = google(&up.url(), false);
    let (status, _, error) = send(&server, ("POST", TEST), &[], r#"{"model":"absent"}"#).await;
    assert_eq!(status, 400);
    assert_eq!(error["errors"][0]["pointer"], "/model");
    let store = server.state.rt.store();
    let (c, reg) = store.get_registered("a.json").unwrap();
    let error = ck_provider::exec::ExecError::local(400, ck_provider::exec::FailureScope::Credential, "invalid_grant");
    assert!(store.reject_refused(&c, reg.registration, &error));
    assert_eq!(send(&server, ("POST", TEST), &[], MODEL).await.0, 409);
    assert_eq!(up.requests(), 0);
}

#[tokio::test]
async fn one_test_at_a_time_until_disconnect_or_timeout() {
    let paused = Reply::json(OK).pause_reply(Arc::default());
    let up = StreamUpstream::start([paused.clone(), paused, Reply::json(OK)]).await;
    let (server, _, path) = proxied(&up);
    for index in 0..2 {
        let mut pending = Box::pin(test(&server, &path, ""));
        tokio::select! {
            result = &mut pending => panic!("ended before dispatch: {result}"),
            () = up.received(index) => {}
        }
        assert_eq!(send(&server, ("POST", &path), &[], "").await.0, 409);
        if index == 1 {
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(60)).await;
            let answer = pending.await;
            assert_eq!(answer["error"]["code"], "timeout", "{answer}");
            assert_eq!(answer["status"], Value::Null);
            tokio::time::resume();
        }
    }
    assert_eq!(test(&server, &path, "").await["ok"], true);
    assert_eq!(up.requests(), 3);
}

fn verify() -> Reply {
    let body = json!({"error":{"status":"PERMISSION_DENIED","message":"verify account","details":[
        {"reason":"VALIDATION_REQUIRED","metadata":{"validation_url":LINK}}]}});
    Reply::status(403, "application/json", body.to_string())
}

#[tokio::test]
async fn verification_link_is_management_only_and_clears_on_reset_success_and_sign_in() {
    let up = StreamUpstream::start([verify(), verify(), Reply::json(GOOGLE_OK), verify()]).await;
    let server = google(&up.url(), false);
    let (_, body) = ordinary_chat(&server, "gemini-3-flash").await;
    assert!(!String::from_utf8_lossy(&body).contains(LINK));
    let rt = &server.state.rt;
    let (_, _, detail) = send(&server, ("GET", ONE), &[], "").await;
    assert_eq!(detail["verification_url"], LINK, "{detail}");
    assert_eq!(detail["status"], "active", "{detail}");
    let cooldowns = rt.cooldowns("a.json");
    assert_eq!(cooldowns.len(), 1);
    assert_eq!(cooldowns[0].model, "gemini-3-flash");
    assert_eq!(cooldowns[0].status, 403);
    let (_, _, list) = send(&server, ("GET", "/admin/v0/credentials"), &[], "").await;
    assert_eq!(list["credentials"][0]["verification_url"], LINK);
    let reset = format!("{ONE}/cooldown/reset");
    assert_eq!(send(&server, ("POST", &reset), &[], "").await.0, 200);
    assert_eq!(rt.store().verification_url("a.json"), None);
    let refused = test(&server, TEST, MODEL).await;
    assert_eq!(refused["verification_url"], LINK, "{refused}");
    let success = test(&server, TEST, MODEL).await;
    assert_eq!(success["ok"], true, "{success}");
    assert_eq!(success["verification_url"], Value::Null);
    assert_eq!(test(&server, TEST, MODEL).await["verification_url"], LINK);
    let db = rt.store().credential_backend();
    db.save(
        &db.auth_dir().join("a.json"),
        br#"{"type":"antigravity","access_token":"new-fake"}"#,
    )
    .unwrap();
    server.state.reconcile_credentials(None);
    assert_eq!(rt.store().verification_url("a.json"), None);
}

async fn ordinary_chat(server: &Served, model: &str) -> (StatusCode, Bytes) {
    let chat = json!({"model": model, "messages": [{"role": "user", "content": "Hi"}]});
    let call = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("content-type", "application/json")
        .extension(ConnectInfo(SocketAddr::from((Ipv4Addr::LOCALHOST, 1))))
        .body(Body::from(chat.to_string()))
        .unwrap();
    let response = server.app.clone().oneshot(call).await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, body)
}

#[tokio::test]
async fn a_test_recovers_the_executors_short_cooldown() {
    let up = StreamUpstream::start([short_cooldown(), Reply::json(GOOGLE_OK), Reply::json(GOOGLE_OK)]).await;
    let server = google(&up.url(), false);
    assert_eq!(test(&server, TEST, MODEL).await["status"], 429);
    assert_eq!(test(&server, TEST, MODEL).await["ok"], true);
    assert_eq!(ordinary_chat(&server, "gemini-3-flash").await.0, StatusCode::OK);
    assert_eq!(up.requests(), 3);
}

#[tokio::test]
async fn a_limit_answered_after_a_reset_leaves_the_account_usable() {
    let release = Arc::new(tokio::sync::Notify::new());
    let limit = Reply::status(429, "application/json", "{}")
        .header("retry-after", "86400")
        .pause_reply(release.clone());
    let up = StreamUpstream::start([limit, Reply::json(OK)]).await;
    let server = kimi(&up);
    let mut pending = Box::pin(ordinary_chat(&server, "kimi-k2"));
    tokio::select! {
        answer = &mut pending => panic!("ended before the reset: {answer:?}"),
        () = up.received(0) => {}
    }
    let reset = format!("{ONE}/cooldown/reset");
    assert_eq!(send(&server, ("POST", &reset), &[], "").await.0, 200);
    release.notify_one();
    assert_eq!(pending.await.0, StatusCode::TOO_MANY_REQUESTS);
    assert!(server.state.rt.cooldowns("a.json").is_empty());
    assert_eq!(ordinary_chat(&server, "kimi-k2").await.0, StatusCode::OK);
}

#[tokio::test]
async fn only_chat_models_qualify_by_price_or_listing_order() {
    let up = StreamUpstream::start([Reply::json(OK), Reply::json(OK)]).await;
    for (models, expected) in [
        ("{name: grok-tts}, {name: small}", "small"),
        ("{name: gpt-image-2}, {name: unpriced}", "unpriced"),
    ] {
        let (server, _, path) = proxied_models(&up, models);
        assert_eq!(test(&server, &path, "").await["model"], expected);
    }
    assert_eq!(up.requests(), 2);
}

#[tokio::test]
async fn excluded_models_do_not_qualify_for_the_default_test() {
    let up = StreamUpstream::start([]).await;
    let server = google(&up.url(), false);
    let hash = send(&server, ("GET", ONE), &[], "").await.2["document_hash"].to_string();
    let patch = r#"{"excluded_models":["*"]}"#;
    assert_eq!(
        send(&server, ("PATCH", ONE), &[("if-match", &hash)], patch).await.0,
        200
    );
    assert_eq!(send(&server, ("POST", TEST), &[], "").await.0, 400);
    assert_eq!(up.requests(), 0);
}

#[tokio::test]
async fn media_only_account_refuses_named_and_default_tests_without_sending() {
    let up = StreamUpstream::start([]).await;
    let (server, _, path) = proxied_models(
        &up,
        "{name: gpt-image-2}, {name: grok-tts}, {name: picture, output-modalities: [image]}, {name: gpt-image-2.6-flare, alias: art}",
    );
    let listing = path.replace("/test", "/models");
    let (status, _, page) = send(&server, ("GET", &listing), &[], "").await;
    assert_eq!(status, 200);
    let models = page["models"].as_array().unwrap();
    assert_eq!(models.len(), 4);
    for model in models {
        assert_eq!(model["excluded"], false);
        assert_eq!(model["testable"], false);
    }
    for body in [
        r#"{"model":"gpt-image-2"}"#,
        r#"{"model":"grok-tts"}"#,
        r#"{"model":"picture"}"#,
        r#"{"model":"art"}"#,
        "",
    ] {
        let (status, _, error) = send(&server, ("POST", &path), &[], body).await;
        assert_eq!(status, 400, "{body}: {error}");
        assert_eq!(error["errors"][0]["pointer"], "/model");
    }
    assert_eq!(up.requests(), 0);
}

const KIMI: &str = r#"{"model":"kimi-k2"}"#;
const GRANT: &str =
    r#"{"access_token":"fake-second","refresh_token":"fake-rotated","token_type":"Bearer","expires_in":36000}"#;

fn kimi(up: &StreamUpstream) -> Served {
    let store = Arc::new(ConfigStore::memory_with("config-version: 8\n"));
    let mut exec = executors();
    exec.devices.kimi = exec.devices.kimi.with_oauth_host(&up.url());
    let rt = crate::testing::management_runtime(store.load().unwrap().config, vec![], exec);
    let server = served_on(rt, store, KEY, "http://127.0.0.1:1/latest", false);
    let login = json!({"type":"kimi", "access_token":"fake-first", "refresh_token":"fake-original",
        "expired":"2099-01-01T00:00:00Z", "base_url":format!("{}/coding", up.url())});
    let db = server.state.rt.store().credential_backend();
    db.save(&db.auth_dir().join("a.json"), login.to_string().as_bytes())
        .unwrap();
    server.state.reconcile_credentials(None);
    server
}

fn unauthorized() -> Reply {
    Reply::status(401, "application/json", r#"{"error":{"message":"expired"}}"#)
}

#[tokio::test]
async fn a_401_refreshes_once_and_success_does_not_cool_the_account() {
    let up = StreamUpstream::start([unauthorized(), Reply::json(GRANT), Reply::json(OK)]).await;
    let server = kimi(&up);
    let answer = test(&server, TEST, KIMI).await;
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(answer["status"], 200);
    let sent = up.captured();
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[0].header("authorization"), Some("Bearer fake-first"));
    assert_eq!(sent[1].path, "/api/oauth/token");
    assert_eq!(sent[2].header("authorization"), Some("Bearer fake-second"));
    assert!(server.state.rt.cooldowns("a.json").is_empty());
}

#[tokio::test]
async fn a_second_401_is_final_and_redacts_both_credentials() {
    let echo = r#"{"error":{"message":"refused fake-first fake-original fake-second fake-rotated"}}"#;
    let up = StreamUpstream::start([
        unauthorized(),
        Reply::json(GRANT),
        Reply::status(401, "application/json", echo),
    ])
    .await;
    let server = kimi(&up);
    let answer = test(&server, TEST, KIMI).await;
    assert_eq!(answer["ok"], false);
    assert_eq!(answer["status"], 401);
    assert_eq!(up.requests(), 3);
    assert!(answer["error"]["message"].as_str().unwrap().contains("refused"));
    assert!(!answer.to_string().contains("fake-"), "{answer}");
    assert_eq!(server.state.rt.cooldowns("a.json")[0].status, 401);
}

#[tokio::test]
async fn a_refused_refresh_returns_the_original_401_without_resending() {
    let refusal = Reply::status(
        400,
        "application/json",
        r#"{"error":"invalid_grant","error_description":"Refresh token revoked"}"#,
    );
    let up = StreamUpstream::start([unauthorized(), refusal]).await;
    let server = kimi(&up);
    let answer = test(&server, TEST, KIMI).await;
    assert_eq!(answer["ok"], false);
    assert_eq!(answer["status"], 401);
    assert_eq!(up.requests(), 2);
    assert_eq!(up.captured()[1].path, "/api/oauth/token");
    assert_eq!(send(&server, ("POST", TEST), &[], KIMI).await.0, 409);
}

fn short_cooldown() -> Reply {
    let limit = r#"{"error":{"status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"RATE_LIMIT_EXCEEDED"}]}}"#;
    Reply::status(429, "application/json", limit).header("retry-after", "60")
}

#[tokio::test]
async fn a_retry_with_a_new_revision_still_bypasses_the_short_cooldown() {
    let release = Arc::new(tokio::sync::Notify::new());
    let up = StreamUpstream::start([
        short_cooldown(),
        unauthorized().pause_reply(release.clone()),
        Reply::json(GOOGLE_OK),
    ])
    .await;
    let mut login = json!({"type":"antigravity", "access_token":"fake-first", "refresh_token":"fake-refresh",
        "project_id":"p", "expired":"2099-01-01T00:00:00Z", "base_url":up.url()});
    let server = with(KEY, &[("a.json", &login.to_string())]);
    assert_eq!(test(&server, TEST, MODEL).await["status"], 429);
    let mut pending = Box::pin(test(&server, TEST, MODEL));
    tokio::select! {
        result = &mut pending => panic!("ended before dispatch: {result}"),
        () = up.received(1) => {}
    }
    // Another refresh has already replaced the token by the time the 401 arrives.
    login["access_token"] = json!("fake-second");
    let db = server.state.rt.store().credential_backend();
    db.save(&db.auth_dir().join("a.json"), login.to_string().as_bytes())
        .unwrap();
    server.state.reconcile_credentials(None);
    release.notify_one();
    let answer = pending.await;
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(up.captured()[2].header("authorization"), Some("Bearer fake-second"));
}

#[tokio::test]
async fn cancelling_a_test_leaves_another_requests_probe_reserved() {
    use ck_provider::candidate::ProviderCandidate;
    use ck_quota::upstream::Choice;

    let limited = Reply::status(429, "application/json", "{}").header("retry-after", "86400");
    let up = StreamUpstream::start([limited, Reply::json(OK).pause_reply(Arc::default())]).await;
    let (server, id, path) = proxied(&up);
    let body = r#"{"model":"big"}"#;
    assert_eq!(test(&server, &path, body).await["status"], 429);
    let rt = &server.state.rt;
    let (c, _) = rt.store().get_registered(&id).unwrap();
    let candidate = ProviderCandidate::new(c, &rt.store().rules(), "big", "big".into(), Default::default());
    let upstream = rt.control.selector().upstream();
    let end = std::time::Instant::now() + Duration::from_secs(3601);
    upstream.acquire(Choice::Sticky { member: &candidate }, end).unwrap();
    assert!(upstream.wait(&id, "big", end).is_some());
    tokio::select! {
        result = test(&server, &path, body) => panic!("ended before cancellation: {result}"),
        () = up.received(1) => {}
    }
    assert!(upstream.wait(&id, "big", end).is_some());
}
