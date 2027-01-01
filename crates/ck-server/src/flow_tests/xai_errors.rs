use std::net::SocketAddr;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};

use super::serving;
use super::stream_upstream::{Reply, StreamUpstream};

const TOO_LONG: &str = r#"{"code":"invalid-argument","error":"Failed to start sampling: [input_too_large] The prompt is too long for this model's context window (561252 tokens > 500000 tokens)"}"#;
const CREDITS: &str = r#"{"code":"personal-team-blocked:spending-limit","error":"You have run out of credits"}"#;
const RESPONSES: &str = "/v1/responses";
const MODEL: &str = "grok-4.6";

fn config(a: &StreamUpstream, b: &StreamUpstream) -> String {
    format!(
        "access: {{api-keys: [demo-key]}}
api-keys:
  xai:
    - {{name: first, priority: 10, base-url: '{}', keys: [{{api-key: key-a}}], models: [{{name: {MODEL}}}]}}
    - {{name: second, base-url: '{}', keys: [{{api-key: key-b}}], models: [{{name: {MODEL}}}]}}
",
        a.url(),
        b.url(),
    )
}

async fn post(addr: SocketAddr, path: &str, body: Value) -> (u16, Value) {
    let response = wreq::Client::new()
        .post(format!("http://{addr}{path}"))
        .bearer_auth("demo-key")
        .json(&body)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    let body = response.text().await.unwrap();
    (
        status,
        serde_json::from_str(&body).unwrap_or_else(|e| panic!("{e}: {body}")),
    )
}

#[tokio::test]
async fn xai_context_limit_stops_before_commitment_in_all_protocols() {
    let a = StreamUpstream::start((0..8).map(|_| Reply::status(400, "application/json", TOO_LONG))).await;
    let b = StreamUpstream::start([]).await;
    let (rt, addr, server) = serving(&config(&a, &b)).await;
    let message = "prompt is too long: 561252 tokens > 500000 maximum";
    for stream in [false, true] {
        let messages = json!([{"role":"user","content":"hi"}]);
        let method = if stream {
            "streamGenerateContent?alt=sse"
        } else {
            "generateContent"
        };
        let gemini = format!("/v1beta/models/{MODEL}:{method}");
        let openai = json!({"type":"invalid_request_error","message":message,"param":null,
            "code":"context_length_exceeded"});
        for (path, input, error) in [
            (
                "/v1/chat/completions",
                json!({"model":MODEL,"messages":messages,"stream":stream}),
                openai.clone(),
            ),
            (RESPONSES, json!({"model":MODEL,"input":"hi","stream":stream}), openai),
            (
                "/v1/messages",
                json!({"model":MODEL,"messages":messages,"max_tokens":8,"stream":stream}),
                json!({"type":"invalid_request_error","message":message}),
            ),
            (
                &gemini,
                json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}]}),
                json!({"code":400,"status":"INVALID_ARGUMENT","message":message}),
            ),
        ] {
            let (status, body) = post(addr, path, input).await;
            assert_eq!(status, 400, "{path}: {body}");
            assert_eq!(body["error"], error, "{path}: {body}");
        }
    }
    assert_eq!((a.requests(), b.requests()), (8, 0));
    let upstream = rt.control.selector().upstream();
    for credential in rt.store.snapshot() {
        assert!(
            upstream
                .records(&credential.id, "xai", Instant::now(), SystemTime::now())
                .is_empty()
        );
    }
    server.abort();
}

fn completed() -> Reply {
    let created = json!({"type":"response.created","response":{"id":"r","model":MODEL,
        "status":"in_progress","output":[]}});
    let completed = json!({"type":"response.completed","response":{"id":"r","object":"response",
        "model":MODEL,"status":"completed","output":[]}});
    Reply::sse(format!("data: {created}\n\ndata: {completed}\n\n"))
}

#[tokio::test]
async fn a_patch_translation_failure_does_not_cool_its_account() {
    let invalid = json!({"type":"response.output_item.added","output_index":0,"item":{
        "type":"function_call","id":"item","call_id":"call","name":"apply_patch","arguments":1}});
    let up = StreamUpstream::start([Reply::sse(format!("data: {invalid}\n\n")), completed()]).await;
    let config = format!(
        "access: {{api-keys: [demo-key]}}\napi-keys:\n  xai:\n    - {{name: one, base-url: '{}', keys: [{{api-key: key-a}}], models: [{{name: {MODEL}}}]}}\n",
        up.url()
    );
    let (rt, addr, server) = serving(&config).await;
    let request = json!({"model":MODEL,"input":"hi","tools":[{"type":"custom","name":"apply_patch"}]});
    let (status, failed) = post(addr, RESPONSES, request).await;
    assert_eq!(
        (status, &failed["error"]["message"]),
        (502, &json!("Invalid boundary input"))
    );
    let (status, answer) = post(addr, RESPONSES, json!({"model":MODEL,"input":"hi"})).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(up.requests(), 2);
    server.abort();
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn xai_spending_limit_cools_the_account_and_fails_over() {
    for (status, hint, wait) in [(402, None, 1800), (403, Some("10"), 1800), (403, Some("2700"), 2700)] {
        let mut reply = Reply::status(status, "application/json", CREDITS);
        if let Some(hint) = hint {
            reply = reply.header("retry-after", hint);
        }
        let a = StreamUpstream::start([reply]).await;
        let b = StreamUpstream::start([completed(), completed()]).await;
        let (rt, addr, server) = serving(&config(&a, &b)).await;
        let input = json!({"model":MODEL,"input":"hi"});
        let before = SystemTime::now();
        for _ in 0..2 {
            let (status, body) = post(addr, RESPONSES, input.clone()).await;
            assert_eq!(status, 200, "{body}");
            assert_eq!(body["status"], "completed");
        }
        assert_eq!((a.requests(), b.requests()), (1, 2));
        let upstream = rt.control.selector().upstream();
        let records: Vec<_> = rt
            .store
            .snapshot()
            .iter()
            .flat_map(|credential| upstream.records(&credential.id, "xai", Instant::now(), SystemTime::now()))
            .collect();
        let account = records
            .iter()
            .find(|r| r.model.is_empty())
            .expect("account-wide cooldown");
        assert!(account.quota.exceeded && account.quota_exhausted, "{account:?}");
        assert_eq!(account.reason, "credential_quota");
        assert_eq!(account.last_error.as_ref().unwrap().http_status, u32::from(status));
        let model = records.iter().find(|r| r.model == MODEL).unwrap();
        assert_eq!(model.reason, "quota");
        let wait = Duration::from_secs(wait);
        let retry = account.next_retry_after.unwrap();
        assert!(
            (before + wait..=SystemTime::now() + wait).contains(&retry),
            "{account:?}"
        );
        server.abort();
    }
}

#[tokio::test]
async fn xai_media_uses_the_same_context_limit_error() {
    let a = StreamUpstream::start([Reply::status(400, "application/json", TOO_LONG)]).await;
    let b = StreamUpstream::start([]).await;
    let model = "grok-imagine-image";
    let (_, addr, server) = serving(&config(&a, &b).replace(MODEL, model)).await;
    let (status, body) = post(addr, "/v1/images/generations", json!({"model":model,"prompt":"a cat"})).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["error"]["code"], "context_length_exceeded");
    assert_eq!(
        body["error"]["message"],
        "prompt is too long: 561252 tokens > 500000 maximum"
    );
    assert_eq!((a.requests(), b.requests()), (1, 0));
    server.abort();
}
