//! The request fields the Codex backend takes, per backend: the output cap, `include`,
//! inline audio and tool schema keywords.

use std::path::Path;

use ck_provider::codec::Operation;
use ck_provider::credential::Credential;
use serde_json::{Value, json};

use crate::common::*;
use crate::support::upstream::{Reply, StreamUpstream};
use crate::support::{Exchange, Streams};

#[derive(Clone, Copy, Debug)]
enum Login {
    ApiKey,
    ChatGpt,
    Siwc,
}

/// The upload of `body` from a `protocol` client under `login`.
async fn sent(login: Login, protocol: &str, body: &Value) -> Value {
    let upstream = StreamUpstream::start([Reply::sse(sse())]).await;
    let (streams, mut exchange) = (Streams::new(), exchange(&upstream));
    match login {
        Login::ApiKey => {}
        Login::ChatGpt => exchange = Exchange::new(oauth(&upstream.url()), MODEL, "/v1/responses"),
        Login::Siwc => {
            let metadata = &mut exchange.credential.metadata;
            metadata.insert("use_siwc".into(), true.into());
            metadata.insert("siwc".into(), json!({"access_token": "siwc-at"}));
        }
    }
    let body = body.to_string();
    let (started, id, _request) = run(&streams, &exchange, protocol, Operation::Generate, body.as_bytes(), 7).await;
    finish(&streams, started.unwrap(), id).await.0.unwrap();
    json_body(&upstream.captured()[0])
}

/// A ChatGPT sign-in, the upstream standing in for its backend.
fn oauth(url: &str) -> Credential {
    let metadata = json!({"type": "codex", "access_token": "oauth-token", "account_id": "acct-1"});
    let path = Path::new("/fake/codex-oauth.json");
    let mut credential =
        ck_provider::credentials::from_document(Path::new("/fake"), path, metadata.as_object().unwrap().clone())
            .unwrap()
            .unwrap();
    credential.attributes.insert("base_url".into(), url.into());
    credential
}

fn chat(extra: Value) -> Value {
    let mut body = json!({"model": "client-model", "messages": [{"role": "user", "content": "hi"}]});
    body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    body
}

#[tokio::test]
async fn the_output_cap_goes_out_with_the_codex_minimum() {
    let responses = |cap: u64| json!({"model": "client-model", "input": "hi", "max_output_tokens": cap});
    for login in [Login::ApiKey, Login::ChatGpt] {
        for (cap, expected) in [(64, 64), (16, 16), (15, 16), (1, 16)] {
            let upload = sent(login, "responses", &responses(cap)).await;
            assert_eq!(upload["max_output_tokens"], expected, "{login:?} {cap}");
        }
    }
    let upload = sent(Login::ApiKey, "chat", &chat(json!({"max_completion_tokens": 8}))).await;
    assert_eq!(upload["max_output_tokens"], 16);
    let fractional = json!({"model": "client-model", "input": "hi", "max_output_tokens": 15.5});
    let upload = sent(Login::ApiKey, "responses", &fractional).await;
    assert_eq!(upload["max_output_tokens"], 15.5);
    let upload = sent(Login::Siwc, "responses", &responses(64)).await;
    assert!(upload.get("max_output_tokens").is_none(), "{upload}");
}

#[tokio::test]
async fn requested_web_search_results_stay_in_include() {
    let body = json!({"model": "client-model", "input": "hi",
        "include": ["web_search_call.results", "web_search_call.action.sources", "unknown"]});
    let upload = sent(Login::ChatGpt, "responses", &body).await;
    assert_eq!(
        upload["include"],
        json!([
            "reasoning.encrypted_content",
            "web_search_call.action.sources",
            "web_search_call.results"
        ])
    );
}

#[tokio::test]
async fn messages_web_search_adds_sources_beside_encrypted_reasoning() {
    let body = json!({"model":"client-model","max_tokens":100,"messages":[{"role":"user","content":"hi"}],
        "tools":[{"type":"web_search_20250305","name":"web_search"}]});
    let upload = sent(Login::ChatGpt, "anthropic", &body).await;
    assert!(
        upload["tools"]
            .as_array()
            .unwrap()
            .contains(&json!({"type":"web_search"}))
    );
    assert_eq!(
        upload["include"],
        json!(["reasoning.encrypted_content", "web_search_call.action.sources"])
    );
}

#[tokio::test]
async fn inline_audio_is_a_data_url_on_the_chatgpt_backend_only() {
    let body = chat(json!({"messages": [{"role": "user", "content": [
        {"type": "text", "text": "listen"},
        {"type": "input_audio", "input_audio": {"data": "UklGRg==", "format": "wav"}},
        {"type": "input_audio", "input_audio": {"data": "SUQz", "format": "mp3"}}]}]}));
    let upload = sent(Login::ChatGpt, "chat", &body).await;
    let content = &upload["input"][0]["content"];
    assert_eq!(
        content[1],
        json!({"type": "input_audio", "audio_url": "data:audio/wav;base64,UklGRg=="}),
        "{upload}"
    );
    assert_eq!(
        content[2],
        json!({"type": "input_audio", "audio_url": "data:audio/mpeg;base64,SUQz"}),
        "{upload}"
    );
    for login in [Login::ApiKey, Login::Siwc] {
        let upload = sent(login, "chat", &body).await;
        assert_eq!(
            upload["input"][0]["content"][1]["input_audio"]["data"], "UklGRg==",
            "{login:?} {upload}"
        );
    }
}

#[tokio::test]
async fn a_supplied_audio_url_is_not_replaced_by_the_inline_data() {
    let part = json!({"type": "input_audio", "audio_url": "data:audio/mpeg;base64,SUQz",
        "input_audio": {"data": "UklGRg==", "format": "wav"}});
    let body = json!({"model": "client-model",
        "input": [{"type": "message", "role": "user", "content": [part]}]});
    let upload = sent(Login::ChatGpt, "responses", &body).await;
    assert_eq!(upload["input"][0]["content"][0], part, "{upload}");
}

#[tokio::test]
async fn tool_schemas_go_out_without_unique_items() {
    let parameters = json!({"type": "object", "properties": {
        "tags": {"type": "array", "items": {"type": "string"}, "uniqueItems": true},
        "uniqueItems": {"type": "boolean"}}});
    let body = chat(json!({"tools": [{"type": "function",
        "function": {"name": "tag", "parameters": parameters}}]}));
    let upload = sent(Login::ChatGpt, "chat", &body).await;
    let properties = &upload["tools"][0]["parameters"]["properties"];
    assert_eq!(
        properties["tags"],
        json!({"type": "array", "items": {"type": "string"}})
    );
    assert_eq!(properties["uniqueItems"], json!({"type": "boolean"}));
}

#[tokio::test]
async fn a_response_keeps_the_effort_reported_by_codex() {
    let reply = sse().replace(
        r#""model":"gpt-5","output""#,
        r#""model":"gpt-5","reasoning":{"effort":"medium"},"output""#,
    );
    let mock = StreamUpstream::start([Reply::sse(reply)]).await;
    let mut exchange = Exchange::new(oauth(&mock.url()), "gpt-6.2-sol", "/v1/responses");
    exchange.streaming = Some(true);
    let body = br#"{"model":"alias","input":"hi","stream":true,"reasoning":{"effort":"ultra"}}"#;
    let streams = Streams::new();
    let (started, id, _request) = run(&streams, &exchange, "responses", Operation::Generate, body, 11).await;
    let (outcome, _, mut stream) = finish(&streams, started.unwrap(), id).await;
    outcome.unwrap();
    assert_eq!(json_body(&mock.captured()[0])["reasoning"]["effort"], "max");
    let reply = egress(
        &streams,
        "responses",
        &mut stream,
        id,
        ck_provider::codec::BodyMode::Streaming,
    )
    .await;
    let completed = reply
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|event| event["type"] == "response.completed")
        .unwrap();
    assert_eq!(completed["response"]["reasoning"]["effort"], "medium");
}
