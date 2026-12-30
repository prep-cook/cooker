//! A Claude Code request on a Claude login goes upstream as the client wrote it.

use std::sync::{Arc, Mutex};

use chrono::TimeDelta;
use serde_json::json;

use super::par_refresh_harness::*;

const ACCOUNT: &str = "5d3f0b52-6c1e-4b7a-9f0e-2a8c4d6e8f10";
const SESSION: &str = "0c9a7f3e-1b2d-4e5f-8a6b-7c8d9e0f1a2b";
const REPLY: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5-20250929\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

/// `body` around the five digits of its `cch`, and the digits.
fn around_cch(body: &str) -> (&str, &str, &str) {
    let (before, after) = body.split_once(" cch=").expect("a cch");
    (before, &after[..5], &after[5..])
}

async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

/// The login is the one the client names in `metadata.user_id`; another login's identity
/// replaces that value.
#[tokio::test]
async fn a_claude_code_body_reaches_the_upstream_unchanged_except_its_cch() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let seen = sent.clone();
    let upstream = serve(axum::Router::new().fallback(move |body: String| {
        seen.lock().unwrap().push(body);
        async { ([("content-type", "text/event-stream")], REPLY) }
    }))
    .await;
    let mut file = claude_file("sk-ant-oat-old-fake", "claude-ref-A", TimeDelta::hours(8));
    file["account_uuid"] = json!(ACCOUNT);
    let disk = Disk::new(&[("claude.json", &file)]).await;
    let proxy = serve(crate::router(runtime_over(disk.backend.clone(), &upstream))).await;

    let user = json!({"device_id": "b".repeat(64), "account_uuid": ACCOUNT, "session_id": SESSION});
    let user = format!(
        r#"{{"device_id":{},"account_uuid":{},"session_id":{}}}"#,
        user["device_id"], user["account_uuid"], user["session_id"]
    );
    let body = format!(
        "{{ \"stream\" : true,\n\t\"metadata\":{{\"user_id\" :{}}},  \"messages\" :[ {{\"content\":[{{\"text\":\"caf\\u00e9 \\/ <b>\",\"type\":\"text\"  }}],\"role\":\"user\"}} ],\n  \"system\":[{{\"text\":\"x-anthropic-billing-header: cc_version=2.1.280.b43; cc_entrypoint=cli; cch=0a1b2;\", \"type\":\"text\"}},{{\"type\":\"text\",\"text\":\"You are Claude Code, Anthropic's official CLI for Claude.\"}}],\r\n \"max_tokens\":  64 ,\"temperature\":1.0,\"model\":\"claude-sonnet-4-5-20250929\" }}",
        json!(user)
    );
    let response = wreq::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .post(format!("{proxy}/v1/messages?beta=true"))
        .header("authorization", "Bearer client-key")
        .header("content-type", "application/json")
        .header("user-agent", "claude-cli/2.1.280 (external, cli)")
        .header("x-app", "cli")
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-beta", "claude-code-20250219,oauth-2025-04-20")
        .header("x-claude-code-session-id", SESSION)
        .header("x-stainless-package-version", "0.112.1")
        .header("x-stainless-runtime-version", "v26.3.0")
        .body(body.clone())
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    let answer = response.text().await.unwrap();
    assert_eq!(status, 200, "{answer}");
    let sent = sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    let (before, cch, after) = around_cch(&sent[0]);
    let (client_before, _, client_after) = around_cch(&body);
    assert_eq!((before, after), (client_before, client_after));
    // XXH64, seed 0x4D659218E32A3268, low 20 bits, of this body with the digits zeroed,
    // the `model` string emptied and `max_tokens` dropped; computed outside this crate.
    assert_eq!(cch, "7db70");
}

#[tokio::test]
async fn claude_parameters_keep_the_sign_in_format_refusal() {
    let upstream = crate::flow::StreamUpstream::start([]).await;
    let file = claude_file("sk-ant-oat-old-fake", "claude-ref-A", TimeDelta::hours(8));
    let disk = Disk::new(&[("claude.json", &file)]).await;
    let proxy = serve(crate::router(runtime_over(disk.backend.clone(), &upstream.url()))).await;
    let response = wreq::Client::new()
        .post(format!("{proxy}/v1/messages"))
        .bearer_auth("client-key")
        .json(&json!({"model":"claude-sonnet-4-5-20250929","max_tokens":64,
            "messages":[{"role":"user","content":"hi"}],"output_config":{"format":{"type":"json_object"}}}))
        .timeout(WAIT)
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    let answer: serde_json::Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
    assert_eq!(status, 400, "{answer}");
    assert_eq!(
        answer["error"]["message"], "Invalid request: unsupported request semantics",
        "{answer}"
    );
    assert_eq!(upstream.requests(), 0);
}
