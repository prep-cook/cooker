//! Model resolution: reusable prompts,
//! configured aliases with their token limits, unknown names and the usage endpoint label.

use serde_json::{Value, json};

use super::par_http2::*;
use crate::*;

const PROMPT_ANSWER: &str = "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_prompt\",\"model\":\"stored-model\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":0,\"total_tokens\":1}}}\n\n";

/// `native`: a Codex key beside the Claude one.
async fn prompt_service(native: bool, cooling: bool) -> (std::sync::Arc<Upstream>, Service) {
    let up = upstream(|sent, _| match sent.key.as_str() {
        "fake-prompt" => event_stream(PROMPT_ANSWER),
        "fake-quota" => quota_reply(),
        _ => answer(&sent.body),
    })
    .await;
    let mut tail = claude(&up.url, &["fake-ok"]).replace("order: [c0]", "order: [c0, native]");
    if native {
        let key = if cooling { "fake-quota" } else { "fake-prompt" };
        tail.push_str(&format!(
            "  codex:\n    - name: native\n      base-url: {}/v1\n      keys:\n        - api-key: {key}\n",
            up.url
        ));
    }
    let service = serve(&tail, 1000);
    (up, service)
}

#[tokio::test(flavor = "multi_thread")]
async fn par_http2_reusable_prompts_route_only_to_native_resolvers_without_a_model() {
    let prompt = json!({"id":"pmpt_test","version":"2","variables":{"name":"Ada"}});
    // (Codex key, model named, cooling, prompt, status)
    let rows = [
        (false, false, false, prompt.clone(), 400),
        (true, false, false, prompt.clone(), 200),
        (false, true, false, prompt.clone(), 200),
        (true, true, false, prompt.clone(), 200),
        (true, false, true, prompt, 429),
        (true, false, false, Value::Null, 400),
        (true, false, false, json!({}), 400),
        (true, false, false, json!({"id":7}), 400),
    ];
    let mut messages = Vec::new();
    for (native, explicit, cooling, prompt, status) in rows {
        for stream in [false, true] {
            let (up, service) = prompt_service(native, cooling).await;
            let mut body = json!({"prompt":prompt,"input":"hi","stream":stream});
            if explicit {
                body["model"] = MODEL.into();
                body["max_output_tokens"] = 5.into();
            }
            let case = format!("native {native} explicit {explicit} cooling {cooling} {body}");
            if cooling {
                let got = post(&service, "/v1/responses", &body.to_string()).await;
                assert_eq!(got.status, 429, "{case}: {}", got.text);
                assert_eq!(up.sent().len(), 1, "{case}");
                up.clear();
            }
            let got = post(&service, "/v1/responses", &body.to_string()).await;
            assert_eq!(got.status, status, "{case}: {}", got.text);
            let sent = up.sent();
            if status == 200 {
                assert_eq!(sent.len(), 1, "{case}");
                if explicit {
                    assert_eq!(sent[0].key, "fake-ok", "{case}");
                    assert_eq!(sent[0].body["model"], MODEL, "{case}");
                } else {
                    assert_eq!(sent[0].key, "fake-prompt", "{case}");
                    assert_eq!(sent[0].body.get("model"), None, "{case}");
                    assert_eq!(sent[0].body["prompt"], body["prompt"], "{case}");
                    assert!(got.text.contains("stored-model"), "{case}: {}", got.text);
                }
                continue;
            }
            assert!(sent.is_empty(), "{case}");
            let error = openai_error(&got)["error"].clone();
            if cooling {
                assert_eq!(error["code"], "model_cooldown", "{case}: {}", got.text);
                assert!(error["reset_seconds"].as_u64().unwrap() > 0, "{case}");
            } else {
                assert_eq!(error["type"], "invalid_request_error", "{case}: {}", got.text);
                let message = if prompt.get("id").is_some_and(Value::is_string) {
                    "model is required"
                } else {
                    "invalid protocol schema"
                };
                if !error["message"].as_str().unwrap().contains(message) {
                    messages.push(format!("{case}: {} lacks {message:?}", got.text));
                }
            }
        }
    }
    // Checked last: routing and refusals above hold whatever the text says.
    assert!(messages.is_empty(), "{}", messages.join("\n"));
}

/// A Claude model the catalog does not have, so nothing but the configuration gives its limit.
pub(super) const UNLISTED: &str = "claude-unlisted";

/// `team/friendly`, an alias of `model` under the account prefix `team`.
pub(super) fn friendly(url: &str, model: &str, force: bool) -> String {
    let models =
        format!("            - name: {model}\n              alias: friendly\n              force-mapping: {force}\n");
    claude_models(url, &[("fake-ok", models)]).replace("      keys:\n", "      prefix: team\n      keys:\n")
}

#[tokio::test(flavor = "multi_thread")]
async fn par_http2_an_alias_reaches_upstream_with_the_configured_token_limit() {
    let catalog = format!("model-catalog: [{{match: {UNLISTED}, overrides: {{default-max-tokens: 777}}}}]\n");
    let payload = "requests:\n  payload:\n    default:\n      - models: [{name: \"*\", protocol: claude}]\n        params: {max_tokens: 16384}\n";
    let both = format!("{catalog}{payload}");
    let unless_system = "requests:\n  payload:\n    default:\n      - models: [{name: \"*\", protocol: claude, not-exist: [system]}]\n        params: {max_tokens: 16384}\n";
    let unlimited = r#"{"model":"team/friendly","messages":[{"role":"user","content":"x"}]}"#;
    let limited = r#"{"model":"team/friendly","max_tokens":5,"messages":[{"role":"user","content":"x"}]}"#;
    let system =
        r#"{"model":"team/friendly","messages":[{"role":"system","content":"s"},{"role":"user","content":"x"}]}"#;
    let rows = [
        (String::new(), limited, true, 200, Some(5)),
        (String::new(), unlimited, true, 400, None),
        (catalog, unlimited, true, 200, Some(777)),
        (both.clone(), unlimited, true, 200, Some(777)),
        (both, unlimited, false, 200, Some(777)),
        (payload.to_owned(), unlimited, true, 200, Some(16384)),
        (payload.to_owned(), unlimited, false, 200, Some(16384)),
        (unless_system.to_owned(), unlimited, false, 200, Some(16384)),
        (unless_system.to_owned(), system, true, 400, None),
        (unless_system.to_owned(), system, false, 400, None),
    ];
    let mut failures = Vec::new();
    for (config, body, force, status, limit) in rows {
        let up = upstream(|sent, _| answer(&sent.body)).await;
        let service = serve(&format!("{config}{}", friendly(&up.url, UNLISTED, force)), 1000);
        let got = post(&service, "/v1/chat/completions", body).await;
        let sent = up.sent().first().map(|s| s.body.clone());
        let sent_limit = sent.as_ref().map(|b| b["max_tokens"].clone());
        let mut wrong = got.status != status || sent_limit != limit.map(Value::from);
        if status == 200 && got.status == 200 {
            wrong |= sent.as_ref().is_none_or(|b| b["model"] != UNLISTED);
            wrong |= force && got.json()["model"] != "friendly";
        }
        if wrong {
            failures.push(format!(
                "{config}{body} force {force}: {} {} sent {sent:?}",
                got.status, got.text
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn par_http2_an_alias_hides_the_upstream_name() {
    let up = upstream(|sent, _| answer(&sent.body)).await;
    let service = serve(&friendly(&up.url, MODEL, true), 1000);
    let auth = format!("Bearer {CLIENT_KEY}");
    let got = get(&service, "/v1/models", &[("authorization", &auth)]).await;
    let ids: Vec<Value> = got.json()["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].clone())
        .collect();
    assert_eq!(ids, ["friendly", "team/friendly"]);
    let body = format!(r#"{{"model":"{MODEL}","max_tokens":5,"messages":[{{"role":"user","content":"x"}}]}}"#);
    let got = post(&service, "/v1/messages", &body).await;
    assert_eq!(got.status, 404, "{}", got.text);
    assert!(up.sent().is_empty());
}

/// An unknown name, and a name only a disabled credential serves, are a 404 before any
/// upstream request.
#[tokio::test(flavor = "multi_thread")]
async fn par_http2_an_unserved_model_is_a_claude_error() {
    let up = upstream(|sent, _| answer(&sent.body)).await;
    let tail = claude(&up.url, &["fake-ok"]);
    let off = format!(
        "  openai-compatibility:\n    - name: off\n      base-url: {}\n      disabled: true\n      keys:\n        - api-key: fake-off\n      models:\n        - name: only-on-the-disabled-key\n",
        up.url
    );
    let service = serve(&format!("{tail}{off}"), 1000);
    for model in ["claude-opus-99", "only-on-the-disabled-key"] {
        let body = format!(r#"{{"model":"{model}","max_tokens":5,"messages":[]}}"#);
        let got = post(&service, "/v1/messages", &body).await;
        assert_eq!(got.status, 404, "{}", got.text);
        let error = claude_error(&got, "not_found_error");
        assert_eq!(
            error["error"]["message"],
            format!("unknown provider for model {model}"),
            "{}",
            got.text
        );
    }
    assert!(up.sent().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn par_http2_a_blank_chat_model_is_a_malformed_request() {
    let service = serve("", 1000);
    let got = post(
        &service,
        "/v1/chat/completions",
        r#"{"model":" ","messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(got.status, 400, "{}", got.text);
}

/// Usage records name the route as gin spells its template.
#[tokio::test(flavor = "multi_thread")]
async fn par_http2_usage_records_name_the_gin_route_template() {
    const REPLY: &str = r#"{"responseId":"r1","modelVersion":"gemini-2.5-pro","candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"hi"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":1,"candidatesTokenCount":1,"totalTokenCount":2}}"#;
    let up = upstream(|_, _| event_stream(format!("data: {REPLY}\n\n"))).await;
    let tail = format!(
        "management: {{secret-key: fake-manager}}\nobservability: {{usage: {{usage-statistics-enabled: true}}}}\napi-keys:\n  gemini:\n    - base-url: {}\n      keys:\n        - api-key: fake-gemini\n          models:\n            - name: gemini-2.5-pro\n",
        up.url
    );
    let service = serve(&tail, 1000);
    let body = r#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#;
    let got = post(&service, "/v1beta/models/gemini-2.5-pro:generateContent", body).await;
    assert_eq!(got.status, 200, "{}", got.text);
    let manager = [("authorization", "Bearer fake-manager")];
    let url = format!("http://127.0.0.1:{}/admin/v0/usage/queue/drain?count=10", service.port);
    let request = wreq::Client::new().post(url).header(manager[0].0, manager[0].1);
    let got = super::par_http2::read(request).await;
    assert_eq!(got.status, 200, "{}", got.text);
    let records = got.json()["records"].take();
    assert_eq!(records.as_array().unwrap().len(), 1);
    assert_eq!(records[0]["endpoint"], "POST /v1beta/models/*action");
}
