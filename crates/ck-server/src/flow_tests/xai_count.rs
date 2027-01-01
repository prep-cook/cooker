use std::net::SocketAddr;
use std::time::Duration;

use serde_json::{Value, json};

use super::serving;
use super::stream_upstream::{Reply, StreamUpstream};

const MODEL: &str = "grok-4.6";
const ALIAS: &str = "team/grok-fast(high)";
const RESPONSES: &str = "/v1/responses/input_tokens";
const TOKENS: &str = r#"{"token_ids":[{"token_id":1,"string_token":"a","token_bytes":[97]},{"token_id":2,"string_token":"b","token_bytes":[98]}]}"#;

fn entries(upstream: &StreamUpstream) -> String {
    format!(
        "api-keys:\n  xai:\n    - {{name: native, prefix: team, base-url: '{}/v1', keys: [{{api-key: test-upstream}}], models: [{{name: {MODEL}, alias: grok-fast}}]}}\n",
        upstream.url()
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

fn cases() -> [(&'static str, Value, Value); 3] {
    let schema = json!({"type":"object"});
    [
        (
            "/v1/messages/count_tokens",
            json!({"model":ALIAS,"system":"policy","tools":[{"name":"lookup","input_schema":schema}],
            "messages":[{"role":"user","content":"question"},{"role":"assistant","content":[
                {"type":"tool_use","id":"call_a","name":"lookup","input":{"q":"tea"}}]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"call_a","content":"result"}]}]}),
            json!({"input_tokens":36}),
        ),
        (
            "/v1beta/models/team/grok-fast(high):countTokens",
            json!({"systemInstruction":{"parts":[{"text":"policy"}]},
            "tools":[{"functionDeclarations":[{"name":"lookup","parametersJsonSchema":schema}]}],
            "contents":[{"role":"user","parts":[{"text":"question"}]},
                {"role":"model","parts":[{"functionCall":{"id":"call_a","name":"lookup","args":{"q":"tea"}}}]},
                {"role":"user","parts":[{"functionResponse":{"id":"call_a","name":"lookup","response":{"text":"result"}}}]}]}),
            json!({"totalTokens":36}),
        ),
        (
            RESPONSES,
            json!({"model":ALIAS,"instructions":"policy","tools":[{"type":"function","name":"lookup","parameters":schema}],
            "input":[{"role":"user","content":[{"type":"input_text","text":"question"},
                {"type":"input_image","image_url":"https://example.invalid/image.jpg"},
                {"type":"input_file","file_id":"file_fixture"}]},
                {"type":"function_call","call_id":"call_a","name":"lookup","arguments":"{\"q\":\"tea\"}"},
                {"type":"function_call_output","call_id":"call_a","output":"result"}]}),
            json!({"object":"response.input_tokens","input_tokens":36}),
        ),
    ]
}

#[tokio::test]
async fn xai_count_routes_project_one_native_request_without_charging() {
    let upstream = StreamUpstream::start((0..3).map(|_| Reply::json(TOKENS))).await;
    let dir = tempfile::tempdir().unwrap();
    let (counts, writer, rt) =
        super::chat_rejection::configured_quota_runtime(&dir, &entries(&upstream), "native").await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(axum::serve(listener, crate::routes::router(rt.clone())).into_future());
    for (path, input, expected) in cases() {
        let (status, body) = post(addr, path, input).await;
        assert_eq!(status, 200, "{path}: {body}");
        assert_eq!(body, expected, "{path}: {:?}", upstream.captured().last());
    }
    let requests = upstream.captured();
    assert_eq!(requests.len(), 3);
    for (i, captured) in requests.iter().enumerate() {
        assert_eq!(captured.method, "POST");
        assert_eq!(captured.path, "/v1/tokenize-text");
        assert_eq!(captured.header("authorization"), Some("Bearer test-upstream"));
        let body: Value = serde_json::from_slice(&captured.body).unwrap();
        assert_eq!(body["model"], MODEL);
        let (result, tool) = match i {
            1 => (
                r#"{"text":"result"}"#,
                r#"{"type":"function","name":"lookup","parameters":{"type":"object"}}"#,
            ),
            _ => (
                "result",
                r#"{"type":"function","name":"lookup","parameters":{"type":"object"}}"#,
            ),
        };
        assert_eq!(
            body,
            json!({"model":MODEL,"text":format!("policy\nquestion\nlookup\n{{\"q\":\"tea\"}}\n{result}\n{tool}")}),
            "case {i}"
        );
    }
    server.abort();
    let _ = server.await;
    rt.finish_shutdown().await.unwrap();
    writer.shutdown().await.unwrap();
    assert_eq!(counts.used("key-2"), 0);
}

#[tokio::test]
async fn xai_count_streams_large_answers_and_rejects_partial_counts() {
    const COUNT: u64 = 166_666;
    const ENTRY: &str = r#"{"token_id":12,"string_token":"\"}é","token_bytes":[34,125,195,169]}"#;
    let body = format!(
        "{{\"token_ids\":[{}{ENTRY}]}}",
        format!("{ENTRY},").repeat(COUNT as usize - 1)
    );
    let upstream = StreamUpstream::start([
        Reply::json(body).throttle(8191, Duration::ZERO),
        Reply::json(r#"{"token_ids":[{"token_id":0},null]}"#),
        Reply::json(r#"{"token_ids":[{"token_id":0}"#),
        Reply::json(TOKENS).cut_after(TOKENS.len() - 1),
    ])
    .await;
    let (rt, addr, server) = serving(&format!("{}access: {{api-keys: [demo-key]}}", entries(&upstream))).await;
    let input = json!({"model":ALIAS,"input":"hi"});
    assert_eq!(
        post(addr, RESPONSES, input.clone()).await,
        (200, json!({"object":"response.input_tokens","input_tokens":COUNT + 4}))
    );
    for _ in 0..3 {
        let (status, body) = post(addr, RESPONSES, input.clone()).await;
        assert!(status >= 400, "{status}: {body}");
        assert!(body.get("input_tokens").is_none(), "{body}");
    }
    assert_eq!(upstream.requests(), 4);
    server.abort();
    let _ = server.await;
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn xai_count_preserves_upstream_errors_without_cooling_the_model() {
    const MISSING: &str = r#"{"code":"not-found","error":"The model grok-4.6 does not exist or your team team-fixture does not have access to it. Verify your model."}"#;
    let errors = [(404, MISSING), (404, "Not found"), (401, "Token refused")];
    let upstream = StreamUpstream::start(
        errors
            .map(|(status, body)| Reply::status(status, "application/json", body))
            .into_iter()
            .chain([Reply::json(TOKENS)]),
    )
    .await;
    let (rt, addr, server) = serving(&format!("{}access: {{api-keys: [demo-key]}}", entries(&upstream))).await;
    let input = json!({"model":ALIAS,"input":"hi"});
    for (status, message) in errors {
        let answer = post(addr, RESPONSES, input.clone()).await;
        assert_eq!(answer.0, status, "{}", answer.1);
        assert_eq!(answer.1["error"]["message"], message);
        let selector = rt.control.selector().upstream();
        for credential in rt.store.snapshot() {
            assert!(
                selector
                    .records(
                        &credential.id,
                        "xai",
                        std::time::Instant::now(),
                        std::time::SystemTime::now()
                    )
                    .is_empty()
            );
        }
    }
    assert_eq!(post(addr, RESPONSES, input).await.0, 200);
    assert_eq!(upstream.requests(), 4);
    server.abort();
    let _ = server.await;
    rt.finish_shutdown().await.unwrap();
}
