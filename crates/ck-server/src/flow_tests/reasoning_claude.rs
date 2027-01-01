use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::stream_upstream::{Reply, StreamUpstream};
use super::{Runtime, serving};

fn reply(model: &str, id: &str, items: &[Value]) -> Reply {
    let opening = json!({"id":id,"object":"response","model":model,"created_at":42,"status":"in_progress","output":[]});
    let mut complete = opening.clone();
    complete["status"] = json!("completed");
    complete["output"] = json!(items);
    complete["usage"] = json!({"input_tokens":5,"output_tokens":2,"total_tokens":7});
    let mut events = vec![json!({"type":"response.created","response":opening})];
    for (index, item) in items.iter().enumerate() {
        events.push(json!({"type":"response.output_item.added","output_index":index,"item":item}));
        events.push(json!({"type":"response.output_item.done","output_index":index,"item":item}));
    }
    events.push(json!({"type":"response.completed","response":complete}));
    let mut stream: String = events.iter().map(|event| format!("data: {event}\n\n")).collect();
    stream.push_str("data: [DONE]\n\n");
    Reply::sse(stream)
}

async fn messages(rt: &Arc<Runtime>, body: &Value) -> Value {
    let request = Request::post("/v1/messages")
        .header(header::AUTHORIZATION, "Bearer demo-key")
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-session-id", "tool-session")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = crate::router(rt.clone()).oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    let bytes = to_bytes(body, 1 << 20).await.unwrap();
    assert_eq!(parts.status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
    serde_json::from_slice(&bytes).unwrap()
}

async fn replay_reasoning(provider: &str, model: &str, family: &str) {
    let signatures: Value = serde_json::from_str(include_str!(
        "../../../ck-translate/tests/fixtures/reasoning-signatures.json"
    ))
    .unwrap();
    let sig = &signatures[family];
    let reason = json!({"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":sig});
    let tool = json!({"type":"function_call","id":"fc_1","call_id":"call_1","name":"lookup","arguments":"{}","status":"completed"});
    let answer = json!({"type":"message","id":"msg_1","role":"assistant","status":"completed","content":[{"type":"output_text","text":"done","annotations":[]}]});
    let script = [
        reply(model, "resp_1", &[reason, tool]),
        reply(model, "resp_2", &[answer]),
    ];
    let a = StreamUpstream::start(script.clone()).await;
    let b = StreamUpstream::start(script).await;
    let alias = if provider == "codex" { "grok-alias" } else { "gpt-alias" };
    let config = format!(
        "access: {{api-keys: [demo-key]}}\nrouting: {{strategy: round-robin, session-affinity: true}}\napi-keys:\n  {provider}:\n    - {{base-url: '{}/v1', keys: [{{api-key: key-a}}], models: [{{name: {model}, alias: {alias}}}]}}\n    - {{base-url: '{}/v1', keys: [{{api-key: key-b}}], models: [{{name: {model}, alias: {alias}}}]}}\n",
        a.url(),
        b.url()
    );
    let (rt, _, server) = serving(&config).await;
    let mut request = json!({"model":alias,"max_tokens":2048,"thinking":{"type":"enabled","budget_tokens":1024},
        "messages":[{"role":"user","content":"look it up"}],
        "tools":[{"name":"lookup","input_schema":{"type":"object"}}]});
    let answer = messages(&rt, &request).await;
    let (account, other) = if a.requests() == 1 { (&a, &b) } else { (&b, &a) };
    assert_eq!(
        answer["content"][0],
        json!({"type":"thinking","thinking":"","signature":sig})
    );
    assert_eq!(answer["content"][1]["id"], "call_1");
    request["messages"].as_array_mut().unwrap().extend([
        json!({"role":"assistant","content":answer["content"]}),
        json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"call_1","content":"found"}]}),
    ]);
    assert_eq!(messages(&rt, &request).await["content"][0]["text"], "done");
    assert_eq!((account.requests(), other.requests()), (2, 0));
    let sent = account.captured();
    for call in &sent {
        let body: Value = serde_json::from_slice(&call.body).unwrap();
        assert_eq!(body["store"], false);
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    }
    let upload: Value = serde_json::from_slice(&sent[1].body).unwrap();
    let input = upload["input"].as_array().unwrap();
    assert_eq!(input.len(), 4, "{upload}");
    assert_eq!(
        input[1],
        json!({"type":"reasoning","summary":[],"encrypted_content":sig})
    );
    assert_eq!(input[2]["type"], "function_call");
    assert_eq!(input[3]["type"], "function_call_output");
    server.abort();
    let _ = server.await;
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn reasoning_claude_codex_replays_to_the_affine_account() {
    replay_reasoning("codex", "gpt-5", "gpt").await;
}

#[tokio::test]
async fn reasoning_claude_xai_replays_to_the_affine_account() {
    replay_reasoning("xai", "grok-4.3", "grok").await;
}
