use super::{live_evict::hold_metadata, resume_asked::CHAT_SSE, websocket_drain::connect};
use crate::management::api::{Management, Options};
use crate::store::config_store::ConfigStore;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request};
use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio_tungstenite::tungstenite::Message;
use tower::ServiceExt as _;

use super::stream_upstream::{Reply, StreamUpstream};
use super::{REPLY, codex_bootstrap::WHOLE};

const RESPONSES: &str = "/v1/responses";
const CHAT: &str = "/v1/chat/completions";
const MESSAGES: &str = "/v1/messages";

fn history(model: &str, rounds: usize, output_bytes: usize) -> Value {
    let mut input = vec![json!({"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]})];
    let output = "z".repeat(output_bytes);
    for i in 0..rounds {
        let id = format!("call_{i}");
        input.push(json!({"type":"reasoning","id":format!("rs_{i}"),"summary":[],"encrypted_content":"x".repeat(200)}));
        input.push(
            json!({"type":"function_call","id":format!("fc_{i}"),"call_id":id,"name":"shell",
            "arguments":json!({"cmd":"y".repeat(60)}).to_string()}),
        );
        input.push(json!({"type":"function_call_output","call_id":id,"output":output}));
    }
    json!({"model":model,"input":input,"stream":false,"store":true,
           "tools":[{"type":"function","name":"shell","parameters":{"type":"object","properties":{"cmd":{"type":"string"}}}}]})
}

fn messages(count: usize) -> Value {
    let text = json!([{"type":"text", "text":"hi"}]);
    let messages: Vec<_> = (0..count)
        .map(|i| json!({"role":if i%2 == 0 {"user"} else {"assistant"}, "content":text}))
        .collect();
    json!({"model":"chat","max_tokens":64,"messages":messages})
}

fn config(upstream: &StreamUpstream) -> String {
    format!(
        "access: {{api-keys: [demo-key]}}
api-keys:
  codex:
    - {{base-url: '{0}/v1', keys: [{{api-key: test}}], models: [{{name: up-model, alias: native}}]}}
  openai-compatibility:
    - {{name: mock, base-url: '{0}/v1', keys: [{{api-key: test}}], models: [{{name: mock-model, alias: chat}}]}}",
        upstream.url()
    )
}

async fn post(app: axum::Router, path: &str, input: Value) -> (u16, HeaderMap, Value) {
    let bytes = serde_json::to_vec(&input).unwrap();
    drop(input);
    let request = Request::post(path)
        .header("content-type", "application/json")
        .header("authorization", "Bearer demo-key")
        .body(Body::from(bytes))
        .unwrap();
    let (parts, body) = app.oneshot(request).await.unwrap().into_parts();
    let bytes = to_bytes(body, 1 << 20).await.unwrap();
    (
        parts.status.as_u16(),
        parts.headers,
        serde_json::from_slice(&bytes).unwrap(),
    )
}

async fn socket(app: axum::Router, turns: Vec<Value>) -> Vec<Value> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(axum::serve(listener, app).into_future());
    let mut client = connect(addr).await;
    let mut results = Vec::new();
    for mut body in turns {
        body["type"] = json!("response.create");
        client.send(Message::text(body.to_string())).await.unwrap();
        loop {
            let frame = client.next().await.unwrap().unwrap();
            let event: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
            if matches!(
                event["type"].as_str(),
                Some("error" | "response.completed" | "response.failed")
            ) {
                results.push(event);
                break;
            }
        }
    }
    client.close(None).await.unwrap();
    server.abort();
    let _ = server.await;
    results
}

#[tokio::test]
async fn websocket_tool_history_reaches_chat() {
    let upstream = StreamUpstream::start([
        Reply::status(404, "application/json", r#"{"error":{"message":"no route"}}"#),
        Reply::sse(CHAT_SSE),
    ])
    .await;
    let rt = crate::testing::runtime(&config(&upstream)).await;
    let events = socket(crate::routes::router(rt.clone()), vec![history("chat", 350, 700)]).await;
    assert_eq!(events[0]["type"], "response.completed", "{events:?}");
    assert_eq!(upstream.captured().last().unwrap().path, CHAT);
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn native_responses_continues_tool_history() {
    let upstream = StreamUpstream::start([Reply::sse(WHOLE), Reply::sse(WHOLE)]).await;
    let rt = crate::testing::runtime(&config(&upstream)).await;
    let app = crate::routes::router(rt.clone());
    let (status, _, first) = post(app.clone(), RESPONSES, history("native", 260, 10)).await;
    assert_eq!(status, 200, "{first}");
    assert!(first["id"].is_string());
    let next = json!({"model":"native","input":"again","previous_response_id":first["id"]});
    let (status, _, second) = post(app, RESPONSES, next).await;
    assert_eq!(status, 200, "{second}");
    assert_eq!(upstream.requests(), 2);
    rt.finish_shutdown().await.unwrap();
}

async fn long_messages(path: &str) {
    let upstream = StreamUpstream::start([Reply::json(REPLY)]).await;
    let rt = crate::testing::runtime(&config(&upstream)).await;
    let (status, _, body) = post(crate::routes::router(rt.clone()), path, messages(3001)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(upstream.requests(), 1);
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn long_chat() {
    long_messages(CHAT).await;
}

#[tokio::test]
async fn long_claude_messages() {
    long_messages(MESSAGES).await;
}

#[tokio::test]
async fn storage_refusals_are_final_or_retryable_and_logged_once() {
    let upstream = StreamUpstream::start([]).await;
    let config = config(&upstream).replace("[demo-key]", "[{key: demo-key, requests-per-minute: 1}]");
    let mut cfg = ck_stream::Config::from_environment().unwrap();
    cfg.max_metadata_bytes = 1 << 20;
    cfg.pool_bytes = Some(32 << 20);
    let rt = crate::testing::runtime_with_streams(&config, ck_stream::Store::open(cfg).unwrap()).await;
    rt.usage_queue().configure(true, &rt.config());
    let dir = tempfile::tempdir().unwrap();
    let management = Management::with_options(
        rt.clone(),
        Arc::new(ConfigStore::memory_with(&config)),
        Options {
            log_dir: Some(dir.path().to_owned()),
            ..Options::default()
        },
    );
    let app = crate::routes::http_service(&rt, management.clone());
    crate::log::TEST_LINES.set(Some(Vec::new()));
    for path in [CHAT, MESSAGES, RESPONSES] {
        let input = if path == RESPONSES {
            history("native", 100, 10)
        } else {
            messages(1051)
        };
        let (status, headers, body) = post(app.clone(), path, input).await;
        assert_eq!(status, 413, "{path} {body}");
        assert!(!headers.contains_key("retry-after"));
        let kind = if path == MESSAGES {
            "request_too_large"
        } else {
            "invalid_request_error"
        };
        assert_eq!(body["error"]["type"], kind);
        assert_eq!(body["error"]["message"], crate::inference::errors::TOO_LARGE.message);
    }
    let turns = socket(app.clone(), vec![history("native", 100, 10); 2]).await;
    for event in turns {
        assert_eq!(event["type"], "error");
        assert_eq!(event["status"], 413, "{event}");
        assert_eq!(event["error"]["code"], "request_too_large");
        assert!(event.get("headers").is_none());
    }
    let held = hold_metadata(&rt.streams, 0);
    let small = json!({"model":"native","input":"private content"});
    let (status, headers, body) = post(app.clone(), RESPONSES, small.clone()).await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(headers["retry-after"], "1");
    let events = socket(app, vec![small]).await;
    assert_eq!(events[0]["status"], 503);
    assert_eq!(events[0]["headers"]["Retry-After"], "1");
    assert_eq!(upstream.requests(), 0);
    assert_eq!(rt.store.stats().failure, 0);
    assert!(rt.usage_queue().pop_oldest(1).is_empty());
    drop(held);
    management.shutdown().await;
    check_logs(dir.path());
    rt.finish_shutdown().await.unwrap();
}

fn check_logs(dir: &std::path::Path) {
    let mut lines = crate::log::TEST_LINES.take().unwrap();
    let mut expected = Vec::new();
    let mut socket_turns = 0;
    for file in std::fs::read_dir(dir).unwrap() {
        let text = std::fs::read_to_string(file.unwrap().path()).unwrap();
        assert!(!text.contains("private content") && !text.contains("shell") && !text.contains("demo-key"));
        let entry: Value = serde_json::from_str(&text).unwrap();
        let code = if entry["status"] == 413 {
            "request_too_large"
        } else {
            "server_busy"
        };
        assert_eq!(entry["refused"], code);
        assert_eq!(entry["attempts"], json!([]));
        let id = entry["request_id"].as_str().unwrap();
        assert!(!id.is_empty());
        let status = &entry["status"];
        expected.push(format!("request_id={id} ref=key-1 status={status} refused={code}"));
        socket_turns += usize::from(entry["method"] == "GET");
    }
    assert_eq!(expected.len(), 7);
    assert_eq!(socket_turns, 3);
    lines.sort();
    expected.sort();
    assert_eq!(lines, expected);
}

async fn send_turn(app: axum::Router, client: Client, turn: Value, expected: u16) -> Value {
    if matches!(client, Client::Socket) {
        let mut event = socket(app, vec![turn]).await.pop().unwrap();
        if expected == 200 {
            assert_eq!(event["type"], "response.completed", "{event}");
            return event["response"].take();
        }
        assert_eq!(event["status"], expected, "{event}");
        assert_eq!(
            event["headers"]["Retry-After"].as_str(),
            (expected == 503).then_some("1")
        );
        return event;
    }
    let (status, headers, body) = post(app, RESPONSES, turn).await;
    assert_eq!(status, expected, "{body}");
    assert_eq!(
        headers.get("retry-after").map(|v| v.to_str().unwrap()),
        (expected == 503).then_some("1")
    );
    body
}

async fn combined_history(client: Client, rounds: usize, expected: u16) {
    let upstream = StreamUpstream::start([Reply::sse(WHOLE), Reply::sse(WHOLE)]).await;
    let mut cfg = ck_stream::Config::from_environment().unwrap();
    cfg.max_metadata_bytes = 4 << 20;
    cfg.pool_bytes = Some(32 << 20);
    let total = (cfg.max_metadata_bytes * 8).div_ceil(7);
    let store = ck_stream::Store::with_metadata_budget(cfg, total).unwrap();
    let rt = crate::testing::runtime_with_streams(&config(&upstream), store).await;
    let app = crate::routes::router(rt.clone());
    let mut turn = history("native", rounds, 10);
    let first = send_turn(app.clone(), client, turn.clone(), 200).await;
    assert!(first["id"].is_string());
    turn["previous_response_id"] = first["id"].clone();
    // Leave room for ingress, but not for expansion, then retry without competition.
    let held = hold_metadata(&rt.streams, if rounds == 90 { 2 << 20 } else { 4 << 20 });
    send_turn(app.clone(), client, turn.clone(), 503).await;
    assert_eq!(upstream.requests(), 1);
    drop(held);
    send_turn(app, client, turn, expected).await;
    assert_eq!(upstream.requests(), if expected == 200 { 2 } else { 1 });
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn oversized_combined_history_is_final() {
    for client in [Client::Http, Client::Socket] {
        combined_history(client, 90, 200).await;
        combined_history(client, 200, 413).await;
    }
}

#[tokio::test]
async fn failover_refusal_is_logged_and_counts_toward_the_minute() {
    let release = Arc::new(tokio::sync::Notify::new());
    let a =
        StreamUpstream::start([Reply::status(500, "application/json", super::BOOM).pause_reply(release.clone())]).await;
    let b = StreamUpstream::start([]).await;
    let config = format!(
        "access: {{api-keys: [{{key: demo-key, requests-per-minute: 1}}]}}\n{}routing:\n  providers:\n    order: [up-a, up-b]\n",
        super::two_entries(&a.url(), &b.url())
    );
    let rt = crate::testing::runtime(&config).await;
    let app = crate::routes::router(rt.clone());
    let mut input = messages(350);
    input["model"] = json!("up-model");
    crate::log::TEST_LINES.set(Some(Vec::new()));
    let run = tokio::spawn(post(app.clone(), CHAT, input));
    a.received(0).await;
    let held = hold_metadata(&rt.streams, rt.streams.used_metadata_bytes() + (32 << 10));
    release.notify_one();
    let (status, headers, body) = run.await.unwrap();
    assert_eq!(status, 503, "{body}");
    assert_eq!(headers["retry-after"], "1");
    assert_eq!(b.requests(), 0);
    let lines = crate::log::TEST_LINES.take().unwrap();
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.contains("status=503 refused=server_busy"))
            .count(),
        1,
        "{lines:?}"
    );
    drop(held);
    let (status, _, body) = post(app, CHAT, serde_json::from_str(super::BODY).unwrap()).await;
    assert_eq!(status, 429, "{body}");
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn gemini_oversized_request_is_final() {
    let upstream = StreamUpstream::start([]).await;
    let mut cfg = ck_stream::Config::from_environment().unwrap();
    cfg.max_metadata_bytes = 1 << 20;
    let rt = crate::testing::runtime_with_streams(&config(&upstream), ck_stream::Store::open(cfg).unwrap()).await;
    let input = json!({"contents":vec![json!({"role":"user", "parts":[{"text":"hi"}]}); 1051]});
    let (status, headers, body) = post(
        crate::routes::router(rt.clone()),
        "/v1beta/models/chat:generateContent",
        input,
    )
    .await;
    assert_eq!(status, 413, "{body}");
    assert!(!headers.contains_key("retry-after"));
    assert_eq!(body["error"]["code"], 413);
    assert_eq!(body["error"]["status"], "RESOURCE_EXHAUSTED");
    assert_eq!(upstream.requests(), 0);
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn overlapping_long_requests_release_all_storage() {
    let gates: Vec<_> = (0..6).map(|_| Arc::new(tokio::sync::Notify::new())).collect();
    let leave = Arc::new(tokio::sync::Notify::new());
    let replies = gates.iter().map(|gate| Reply::json(REPLY).pause_reply(gate.clone()));
    let upstream = StreamUpstream::start(replies.chain([
        Reply::sse(WHOLE),
        Reply::sse(WHOLE),
        Reply::json(REPLY).pause_reply(leave.clone()),
        Reply::status(500, "application/json", super::BOOM),
    ]))
    .await;
    let clock = Arc::new(ck_stream::ManualClock::default());
    let mut cfg = ck_stream::Config::from_environment().unwrap();
    cfg.pool_bytes = Some(64 << 20);
    let store = ck_stream::Store::with_clock(cfg, clock.clone()).unwrap();
    let rt = crate::testing::runtime_with_streams(&config(&upstream), store).await;
    let app = crate::routes::router(rt.clone());
    let jobs: Vec<_> = gates
        .iter()
        .map(|_| tokio::spawn(post(app.clone(), CHAT, messages(400))))
        .collect();
    tokio::time::timeout(std::time::Duration::from_secs(30), upstream.received(jobs.len() - 1))
        .await
        .unwrap();
    assert!(rt.streams.used_metadata_bytes() > 0);
    for gate in gates {
        gate.notify_one();
    }
    for job in jobs {
        let (status, _, body) = job.await.unwrap();
        assert_eq!(status, 200, "{body}");
    }
    let released = |case| {
        clock.advance(std::time::Duration::from_secs(61 * 60));
        rt.streams.tick().unwrap();
        // A stored request expires on the pass after its dependent response.
        rt.streams.tick().unwrap();
        assert_eq!(rt.streams.used_frames(), 0, "{case}");
        assert_eq!(rt.streams.used_metadata_bytes(), 0, "{case}");
    };
    released("overlap");

    let (status, _, first) = post(app.clone(), RESPONSES, history("native", 100, 10)).await;
    assert_eq!(status, 200, "{first}");
    let next = json!({"model":"native","input":"again","previous_response_id":first["id"]});
    let (status, _, second) = post(app.clone(), RESPONSES, next).await;
    assert_eq!(status, 200, "{second}");
    released("continuation");

    let index = upstream.requests();
    let client = tokio::spawn(post(app.clone(), CHAT, messages(400)));
    tokio::time::timeout(std::time::Duration::from_secs(30), upstream.received(index))
        .await
        .unwrap();
    client.abort();
    assert!(client.await.unwrap_err().is_cancelled());
    leave.notify_one();
    rt.tasks.close();
    tokio::time::timeout(std::time::Duration::from_secs(30), rt.tasks.wait())
        .await
        .unwrap();
    rt.tasks.reopen();
    released("disconnect");

    let (status, _, error) = post(app, CHAT, messages(400)).await;
    assert!(status >= 500, "{error}");
    assert_eq!(upstream.requests(), index + 2);
    released("upstream error");
    rt.finish_shutdown().await.unwrap();
}

fn native_usage(items: usize) -> Value {
    let mut usage = json!({
        "input_tokens": 7, "output_tokens": 2, "total_tokens": 9,
        "input_tokens_details": {"cached_tokens": 3, "cache_write_tokens": 0}, "output_tokens_details": {"reasoning_tokens": 1},
        "codex_rollout_budget_units": 1.25, "server_side_tool_usage_details": {"web_search_calls": 2}
    });
    if items > 0 {
        let counts = json!({"input_tokens":7,"cached_tokens":0,"cache_write_tokens":0,"output_tokens":0});
        let mut entry = counts.clone();
        entry["content"] = json!([counts]);
        let mut attribution = json!({"items": {}, "request_fields": [["雪\"}]"]]});
        for i in 0..items {
            attribution["items"][format!("item_{i:032}")] = entry.clone();
        }
        usage["attribution"] = attribution;
    }
    usage
}

#[derive(Clone, Copy, Debug)]
enum Client {
    Http,
    Stream,
    Socket,
}

async fn completed(app: axum::Router, client: Client) -> Value {
    let mut input = json!({"model":"up-model", "input":"hi"});
    if matches!(client, Client::Socket) {
        let mut event = socket(app, vec![input]).await.pop().unwrap();
        assert_eq!(event["type"], "response.completed");
        return event["response"].take();
    }
    let stream = matches!(client, Client::Stream);
    input["stream"] = json!(stream);
    let mut request = Request::post(RESPONSES)
        .header("content-type", "application/json")
        .header("authorization", "Bearer demo-key");
    if stream {
        request = request.header("x-ck-stream-cursor", "v1.e.0");
    }
    let request = request.body(Body::from(input.to_string())).unwrap();
    let (parts, body) = app.clone().oneshot(request).await.unwrap().into_parts();
    assert_eq!(parts.status, 200);
    let bytes = to_bytes(body, 16 << 20).await.unwrap();
    if !stream {
        return serde_json::from_slice(&bytes).unwrap();
    }
    let replay = Request::get("/v1/streams?after=v1.e.0")
        .header("authorization", "Bearer demo-key")
        .header("x-ck-stream-id", &parts.headers["x-ck-stream-id"])
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(replay).await.unwrap();
    assert_eq!(response.status(), 200);
    assert!(to_bytes(response.into_body(), 16 << 20).await.unwrap() == bytes);
    for line in std::str::from_utf8(&bytes).unwrap().lines() {
        if let Some(data) = line.strip_prefix("data: ") {
            let mut event: Value = serde_json::from_str(data).unwrap();
            if event["type"] == "response.completed" {
                return event["response"].take();
            }
        }
    }
    panic!("missing response.completed");
}

async fn billed(client: Client, items: usize) -> (Value, crate::observability::usage_costs::Counts, u64) {
    use crate::observability::usage_costs::Group;
    let usage = native_usage(items);
    let answer = WHOLE.replace(
        r#""status":"completed","output":[]"#,
        &format!(r#""status":"completed","output":[],"service_tier":"priority","usage":{usage}"#),
    );
    let upstream = StreamUpstream::start([Reply::sse(answer)]).await;
    let entries = format!(
        "observability: {{usage: {{usage-statistics-enabled: true}}}}
model-prices: [{{match: up-model, input: 1, output: 2}}]
api-keys:
  codex:
    - {{base-url: '{}', keys: [{{api-key: test}}], models: [{{name: up-model}}]}}\n",
        upstream.url()
    );
    let dir = tempfile::tempdir().unwrap();
    let (counts, writer, rt) = super::chat_rejection::configured_quota_runtime(&dir, &entries, "codex").await;
    rt.usage_queue().configure(true, &rt.config());
    let answer = completed(crate::routes::router(rt.clone()), client).await;
    assert_eq!(answer["status"], "completed");
    assert!(answer["usage"] == usage, "{client:?}, {items}: usage changed");
    rt.tasks.close();
    rt.tasks.wait().await;
    let records = rt.usage_queue().pop_oldest(2);
    assert_eq!(records.len(), 1);
    let mut row: Value = serde_json::from_slice(&records[0]).unwrap();
    row.as_object_mut().unwrap().retain(|name, _| {
        matches!(
            name.as_str(),
            "tokens"
                | "token_breakdown"
                | "dimensions"
                | "service_tier"
                | "response_service_tier"
                | "usage_observed"
                | "failed"
        )
    });
    let costs = rt
        .costs
        .report(chrono::NaiveDate::MIN..=chrono::NaiveDate::MAX, Group::ClientKey);
    assert_eq!(costs.len(), 1);
    let cost = *costs.values().next().unwrap();
    rt.finish_shutdown().await.unwrap();
    writer.shutdown().await.unwrap();
    (row, cost, counts.used("key-2"))
}

#[tokio::test]
async fn large_usage_completes_and_is_charged() {
    for client in [Client::Http, Client::Stream, Client::Socket] {
        let baseline = billed(client, 0).await;
        assert_eq!(baseline.0["tokens"]["total_tokens"], 9);
        assert_eq!(baseline.0["dimensions"]["web_search_calls"], 2);
        assert!(baseline.1.cost_nano_usd > 0);
        assert_eq!(baseline.2, 9);
        for items in [5401, 15001] {
            assert_eq!(billed(client, items).await, baseline, "{client:?}, {items}");
        }
    }
}

#[tokio::test]
async fn large_usage_over_limit_does_not_complete() {
    let answer = WHOLE.replace(
        r#""status":"completed","output":[]"#,
        &format!(
            r#""status":"completed","output":[],"usage":{{"extra":"{}"}}"#,
            "a".repeat(16 << 20)
        ),
    );
    let upstream = StreamUpstream::start([Reply::sse(answer)]).await;
    let rt = crate::testing::runtime(&config(&upstream)).await;
    let (status, _, body) = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        post(
            crate::routes::router(rt.clone()),
            RESPONSES,
            json!({"model":"native", "input":"hi"}),
        ),
    )
    .await
    .unwrap();
    assert_eq!(status, 500, "{body}");
    assert!(body["error"].is_object());
    rt.finish_shutdown().await.unwrap();
}
