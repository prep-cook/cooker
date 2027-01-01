//! The models the accounts offer, read by the running server: the `max_tokens` a Claude
//! upstream gets for a request without one, and the effort levels of a configured model.

use serde_json::{Value, json};

use super::*;

const MANAGEMENT_KEY: &str = "dummy-model-limits-management";
const SONNET: &str = "claude-sonnet-4-5-20250929";

/// One Claude key; `models` is its `models` list, empty for the default one.
fn claude(mock: &Mock, models: &str) -> Service {
    provider("claude", mock, models)
}

fn provider(kind: &str, mock: &Mock, models: &str) -> Service {
    let models = if models.is_empty() {
        String::new()
    } else {
        format!(", models: [{models}]")
    };
    let mut service = Service::configured(
        false,
        &format!(
            "management: {{secret-key: {MANAGEMENT_KEY}}}\napi-keys:\n  {kind}:\n    - name: up\n      base-url: {}\n      keys: [{{api-key: {UPSTREAM_KEY}{models}}}]\n",
            mock.base_url().trim_end_matches("/v1"),
        ),
    );
    service.start();
    service
}

fn claude_answer() -> Reply {
    let message = json!({"id": "msg_1", "type": "message", "role": "assistant", "model": SONNET, "content": [],
        "stop_reason": null, "usage": {"input_tokens": 2, "output_tokens": 1}});
    let events = [
        json!({"type": "message_start", "message": message}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "hi"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 3}}),
        json!({"type": "message_stop"}),
    ];
    Reply::Sse {
        events: events.iter().map(Value::to_string).collect(),
        hold_before: None,
        truncate: false,
    }
}

fn send(service: &Service, path: &str, body: &Value) -> Response {
    http::post_to(service.port, path, None, &[], &body.to_string())
}

/// The body the upstream got for a request that must succeed.
fn sent(service: &Service, mock: &Mock, answer: Reply, path: &str, body: &Value) -> Value {
    mock.push(answer);
    let reply = send(service, path, body);
    assert_eq!(reply.status, 200, "{path}: {}\n{}", reply.body, service.log());
    upstream_body(mock.seen().last().unwrap())
}

fn upload(service: &Service, account: &Value) {
    let reply = http::post_to(
        service.port,
        "/admin/v0/credentials?name=account.json",
        Some(MANAGEMENT_KEY),
        &[("If-None-Match", "*")],
        &account.to_string(),
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
}

fn chat(model: &str) -> Value {
    json!({"model": model, "messages": [{"role": "user", "content": "hi"}]})
}

#[test]
fn a_claude_request_without_a_limit_gets_the_models_own() {
    let mock = Mock::start(Vec::new());
    let listed = format!(
        "{{name: {SONNET}}}, {{name: claude-opus-5-5, alias: house-opus}}, {{name: claude-opus-4-6, alias: forced-opus, force-mapping: true}}"
    );
    for (models, model, limit) in [
        ("", SONNET, 64000),
        ("", "claude-opus-5-5", 128_000),
        (&listed, SONNET, 64000),
        (&listed, "house-opus", 128_000),
        (&listed, "forced-opus", 128_000),
    ] {
        let service = claude(&mock, models);
        let gemini = format!("/v1beta/models/{model}:generateContent");
        for (path, body) in [
            ("/v1/chat/completions", chat(model)),
            ("/v1/responses", json!({"model": model, "input": "hi"})),
            (
                &gemini,
                json!({"contents": [{"role": "user", "parts": [{"text": "hi"}]}]}),
            ),
        ] {
            let sent = sent(&service, &mock, claude_answer(), path, &body);
            assert_eq!(sent["max_tokens"], limit, "{models:?} {model} {path}");
        }
    }
}

/// Claude takes a budget above `max_tokens` only with interleaved thinking, so a translated budget
/// is lowered to fit the limit cooker fills in.
#[test]
fn a_thinking_budget_above_the_default_limit_is_lowered() {
    let mock = Mock::start(Vec::new());
    let service = claude(&mock, "");
    let body = json!({"contents": [{"role": "user", "parts": [{"text": "hi"}]}],
        "generationConfig": {"thinkingConfig": {"thinkingBudget": 100_000}}});
    let path = format!("/v1beta/models/{SONNET}:generateContent");
    let sent = sent(&service, &mock, claude_answer(), &path, &body);
    assert_eq!(sent["max_tokens"], 64000);
    assert_eq!(sent["thinking"]["type"], "enabled", "{sent}");
    assert_eq!(sent["thinking"]["budget_tokens"], 63_999, "{sent}");
}

/// `house-haiku` is no catalog model: only an account that offers it says what its limit is.
#[test]
fn an_added_or_removed_account_changes_the_limit_without_a_restart() {
    let mock = Mock::start(Vec::new());
    let service = claude(&mock, "{name: house-haiku, alias: public}");
    let unlimited = |when: &str| {
        let body = sent(
            &service,
            &mock,
            claude_answer(),
            "/v1/chat/completions",
            &chat("public"),
        );
        assert!(body["max_tokens"].is_null(), "{when}: {body}");
    };
    unlimited("before the account");
    let account = json!({"type": "claude", "access_token": "fake-access", "refresh_token": "fake-refresh",
        "expired": "2099-01-01T00:00:00Z", "email": "a@example.invalid",
        "models": [{"name": "claude-haiku-4-5-20251001", "alias": "house-haiku"}]});
    upload(&service, &account);
    let body = sent(
        &service,
        &mock,
        claude_answer(),
        "/v1/chat/completions",
        &chat("public"),
    );
    assert_eq!(body["max_tokens"], 64000);
    let account = |method: &str, condition: Option<&str>| {
        let bearer = format!("Bearer {MANAGEMENT_KEY}");
        let mut headers = vec![("Authorization", bearer.as_str())];
        headers.extend(condition.map(|hash| ("If-Match", hash)));
        let host = format!("127.0.0.1:{}", service.port);
        let path = "/admin/v0/credentials/account.json";
        management_http::request(service.port, method, path, &host, &headers)
    };
    let stored = account("GET", None).json()["document_hash"]
        .as_str()
        .unwrap()
        .to_owned();
    let reply = account("DELETE", Some(&format!("\"{stored}\"")));
    assert_eq!(reply.status, 204, "{}", reply.body);
    unlimited("after the account");
}

/// Listing a catalog model under a key keeps the catalog's effort levels.
#[test]
fn a_configured_model_keeps_its_catalog_levels() {
    let mock = Mock::start(Vec::new());
    let service = provider("gemini", &mock, "{name: gemini-3.1-pro-preview}");
    let answer = json!({"candidates": [{"content": {"role": "model", "parts": [{"text": "hi"}]},
        "finishReason": "STOP", "index": 0}], "modelVersion": "gemini-3.1-pro-preview",
        "usageMetadata": {"promptTokenCount": 2, "candidatesTokenCount": 3, "totalTokenCount": 5}});
    let answer = Reply::Json(200, answer.to_string());
    let mut body = chat("gemini-3.1-pro-preview");
    body["reasoning_effort"] = json!("xhigh");
    let sent = sent(&service, &mock, answer, "/v1/chat/completions", &body);
    assert_eq!(
        sent["generationConfig"]["thinkingConfig"]["thinkingLevel"], "high",
        "{sent}"
    );
}

/// Antigravity offers the same model name with other thinking limits; the Claude request keeps
/// Claude's effort levels.
#[test]
fn another_providers_registration_does_not_answer_for_claude() {
    let mock = Mock::start(Vec::new());
    let service = claude(&mock, "{name: claude-sonnet-4-6, alias: public}");
    upload(
        &service,
        &json!({"type": "antigravity", "access_token": "fake-access", "refresh_token": "fake-refresh",
            "base_url": mock.base_url(), "expired": "2099-01-01T00:00:00Z", "project_id": "p",
            "email": "a@example.invalid"}),
    );
    let mut body = chat("public");
    body["reasoning_effort"] = json!("xhigh");
    let sent = sent(&service, &mock, claude_answer(), "/v1/chat/completions", &body);
    assert_eq!(sent["max_tokens"], 64000);
    assert_eq!(sent["output_config"]["effort"], "high", "{sent}");
}
