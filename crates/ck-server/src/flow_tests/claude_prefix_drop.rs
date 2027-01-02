//! The client owns Messages thinking policy, but a translated continuation cannot set it.
use super::responses_count::claude_loopback;
use super::stream_upstream::{Captured, Reply, StreamUpstream};
use axum::body::{Body, to_bytes};
use axum::http::Request;
use serde_json::{Value, json};
use tower::ServiceExt as _;

const MODEL: &str = "claude-haiku-5-5";
const BETA: &str = "thinking-binding-controls-2026-08-01";
const RESPONSES: &str = "/v1/responses";

fn config(address: &str) -> String {
    format!(
        "access: {{api-keys: [demo-key]}}\napi-keys:\n  claude:\n    - {{{address}keys: [{{api-key: fixture}}], models: [{{name: {MODEL}}}]}}\n"
    )
}

fn answer(block: Value) -> Reply {
    let events = [
        json!({"type":"message_start","message":{"id":"msg_test","type":"message","role":"assistant",
            "model":MODEL,"content":[],"usage":{"input_tokens":3,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":block}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":"ok"}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}),
        json!({"type":"message_stop"}),
    ];
    Reply::sse(
        events
            .iter()
            .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
            .collect::<String>(),
    )
}

async fn post(router: &axum::Router, path: &str, body: &Value, cli: bool) -> Value {
    let mut req = Request::post(path)
        .header("authorization", "Bearer demo-key")
        .header("content-type", "application/json");
    if cli {
        req = req
            .header("user-agent", "claude-cli/2.1.280 (external, cli)")
            .header("x-app", "cli")
            .header("anthropic-beta", "claude-code-20250219")
            .header("x-stainless-package-version", "0.112.1")
            .header("x-stainless-runtime-version", "v26.3.0");
    }
    let response = router
        .clone()
        .oneshot(req.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    assert_eq!(status, 200, "{bytes:?}");
    serde_json::from_slice(&bytes).unwrap()
}

async fn continuation(router: &axum::Router) -> Value {
    let turn = |tool: &str, instructions: &str| {
        json!({"model":MODEL,"store":true,"input":"question",
        "reasoning":{"effort":"high"},"instructions":instructions,
        "tools":[{"type":"function","name":tool,"parameters":{"type":"object","properties":{}}}]})
    };
    let first = post(router, RESPONSES, &turn("lookup", "Be brief."), false).await;
    let mut next = turn("search", "Explain fully.");
    next["previous_response_id"] = first["id"].clone();
    next
}

fn check(sent: &Captured, policy: Option<&str>) -> Value {
    let body: Value = serde_json::from_slice(&sent.body).unwrap();
    assert_eq!(body["thinking"]["type"], "adaptive", "{body}");
    assert_eq!(
        body["thinking"].get("block_binding").cloned(),
        policy.map(|p| json!({"prefix_mismatch_behavior":p})),
        "{body}"
    );
    assert_eq!(
        sent.header("anthropic-beta")
            .unwrap_or_default()
            .split(',')
            .filter(|b| b.trim() == BETA)
            .count(),
        usize::from(policy.is_some())
    );
    body
}

#[tokio::test]
async fn changed_prefix_binds_only_translated_history() {
    let signed = json!({"type":"thinking","thinking":"plan","signature":"c2ln"});
    let message = || {
        Reply::json(
            json!({"id":"msg_native","type":"message","role":"assistant","model":MODEL,
        "content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":1}})
            .to_string(),
        )
    };
    let upstream = StreamUpstream::start([answer(signed.clone()), answer(signed.clone()), message(), message()]).await;
    let mut rt = crate::testing::runtime(&config("")).await;
    let tls = claude_loopback(&mut rt, &upstream).await;
    let router = crate::router(rt);
    let next = continuation(&router).await;
    post(&router, RESPONSES, &next, false).await;
    let native = json!({"model":MODEL,"max_tokens":4096,"stream":false,"thinking":{"type":"adaptive"},
        "messages":[{"role":"user","content":"question"},{"role":"assistant","content":[
            {"type":"redacted_thinking","data":"eA=="},{"type":"text","text":"ok"}]},
            {"role":"user","content":[{"type":"text","text":"more","cache_control":{"type":"ephemeral"}}]}]});
    post(&router, "/v1/messages", &native, false).await;
    let user = json!({"device_id":"b".repeat(64),"session_id":"0c9a7f3e-1b2d-4e5f-8a6b-7c8d9e0f1a2b"});
    let mut cli = native.clone();
    cli["metadata"] = json!({"user_id":user.to_string()});
    post(&router, "/v1/messages", &cli, true).await;
    tls.abort();
    let sent = upstream.captured();
    assert_eq!(check(&sent[0], None)["tools"][0]["name"], "lookup");
    assert_eq!(check(&sent[2], None), native);
    check(&sent[3], None);
    assert_eq!(std::str::from_utf8(&sent[3].body).unwrap(), cli.to_string());
    let body = check(&sent[1], Some("drop_block"));
    assert_eq!(body["messages"][1]["content"][0], signed);
    assert_eq!(body["tools"][0]["name"], "search");
    assert!(body["system"].to_string().contains("Explain fully."));
}

#[tokio::test]
async fn count_binds_redacted_history() {
    let redacted = json!({"type":"redacted_thinking","data":"eA=="});
    let count = Reply::json(r#"{"input_tokens":23}"#);
    let upstream = StreamUpstream::start([answer(redacted.clone()), count.clone(), count.clone(), count]).await;
    let rules = "requests:
  payload:
    override:
      - models: [{name: '*', match: [{system: 'Use policy.'}]}]
        params: {thinking.block_binding.prefix_mismatch_behavior: error, betas: [operator-feature]}
";
    let mut rt = crate::testing::runtime(&(config("") + rules)).await;
    let tls = claude_loopback(&mut rt, &upstream).await;
    let router = crate::router(rt);
    let mut next = continuation(&router).await;
    let path = "/v1/responses/input_tokens";
    post(&router, path, &next, false).await;
    next["instructions"] = json!("Use policy.");
    post(&router, path, &next, false).await;
    next.as_object_mut().unwrap().remove("reasoning");
    next.as_object_mut().unwrap().remove("instructions");
    post(&router, path, &next, false).await;
    tls.abort();
    let sent = upstream.captured();
    assert_eq!(sent[1].path, "/v1/messages/count_tokens?beta=true");
    check(&sent[2], Some("error"));
    assert!(sent[2].header("anthropic-beta").unwrap().contains("operator-feature"));
    let implicit: Value = serde_json::from_slice(&sent[3].body).unwrap();
    assert!(implicit.get("thinking").is_none(), "{implicit}");
    let body = check(&sent[1], Some("drop_block"));
    assert_eq!(body["messages"][1]["content"][0], redacted);
}

/// A relay may not know the policy, and at the official API a request that names no thinking
/// mode cannot carry it: both send the conversation once more without its thinking.
#[tokio::test]
async fn rejected_history_is_sent_again_without_its_thinking() {
    let signed = json!({"type":"thinking","thinking":"plan","signature":"c2ln"});
    for official in [false, true] {
        let rejected = Reply::status(
            400,
            "application/json",
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"Invalid signature"}}"#,
        );
        let upstream = StreamUpstream::start([answer(signed.clone()), rejected, answer(signed.clone())]).await;
        let address = if official {
            String::new()
        } else {
            format!("base-url: '{}', ", upstream.url())
        };
        let mut rt = crate::testing::runtime(&config(&address)).await;
        let tls = claude_loopback(&mut rt, &upstream).await;
        let router = crate::router(rt);
        let mut next = continuation(&router).await;
        if official {
            next.as_object_mut().unwrap().remove("reasoning");
        }
        post(&router, RESPONSES, &next, false).await;
        tls.abort();
        let sent = upstream.captured();
        assert_eq!(sent.len(), 3);
        for (request, content) in sent[1..].iter().zip([&signed, &json!({"type":"text","text":"ok"})]) {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(&body["messages"][1]["content"][0], content, "{body}");
            assert_eq!(body.get("thinking").is_none(), official, "{body}");
            assert!(body["thinking"].get("block_binding").is_none(), "{body}");
            assert!(!request.header("anthropic-beta").unwrap_or_default().contains(BETA));
        }
    }
}
