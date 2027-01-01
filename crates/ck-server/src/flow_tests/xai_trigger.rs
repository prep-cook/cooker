use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::chat_rejection::{assert_seven_tokens_are_saved, configured_quota_runtime};
use super::stream_upstream::{Reply, StreamUpstream};
use super::{OWNER_RESULTS, Runtime, Selected};

const MODEL: &str = "grok-4.3";
const COMPACTION_CONTENT: &str =
    "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8gISIjJCUmJygpKissLS4vMDEyMzQ1Njc4OTo7PD0+Pw";

fn trigger(stream: bool) -> Value {
    json!({"model":MODEL,"stream":stream,"input":[{"role":"user","content":"history"},
        {"type":"compaction_trigger"}],"tools":[{"type":"function","name":"lookup","parameters":{"type":"object"}}],
        "tool_choice":"required"})
}

fn answer() -> Value {
    json!({"id":"cmp_response","object":"response.compaction","model":MODEL,"created_at":1700000002,
        "output":[{"type":"compaction","id":"cmp_item","encrypted_content":COMPACTION_CONTENT}],
        "usage":{"input_tokens":5,"output_tokens":2,"total_tokens":7,
            "input_tokens_details":{"cached_tokens":2},"output_tokens_details":{"reasoning_tokens":1}}})
}

fn xai(upstream: &StreamUpstream) -> String {
    format!(
        "api-keys:\n  xai:\n    - {{base-url: '{}/v1', disable-cooling: true, keys: [{{api-key: fixture, websockets: true}}]}}\n",
        upstream.url()
    )
}

async fn post(rt: &Arc<Runtime>, body: Value) -> (StatusCode, String, String) {
    let request = Request::post("/v1/responses")
        .header(header::AUTHORIZATION, "Bearer demo-key")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = crate::router(rt.clone()).oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    let content_type = parts.headers[header::CONTENT_TYPE].to_str().unwrap().to_owned();
    let bytes = to_bytes(body, 1 << 20).await.unwrap();
    (parts.status, content_type, String::from_utf8(bytes.to_vec()).unwrap())
}

fn assert_compact_requests(upstream: &StreamUpstream, count: usize) {
    for sent in &upstream.captured()[..count] {
        assert_eq!(sent.path, "/v1/responses/compact");
        assert_eq!(sent.header("accept"), Some("application/json"));
        let body: Value = serde_json::from_slice(&sent.body).unwrap();
        assert_eq!(body["input"], json!([{"role":"user","content":"history"}]));
        for field in ["stream", "tools", "tool_choice"] {
            assert!(body.get(field).is_none(), "{field}: {body}");
        }
    }
}

fn assert_compaction(response: &Value) {
    assert_eq!(response["output"].as_array().unwrap().len(), 1);
    let item = &response["output"][0];
    let expected = answer();
    for field in ["type", "id", "encrypted_content"] {
        assert_eq!(item[field], expected["output"][0][field]);
    }
    assert_eq!(item["status"], "completed");
}

fn assert_usage(response: &Value) {
    let mut usage = response["usage"].clone();
    assert_eq!(
        usage["input_tokens_details"]
            .as_object_mut()
            .unwrap()
            .remove("cache_write_tokens"),
        Some(json!(0))
    );
    assert_eq!(usage, answer()["usage"]);
}

#[tokio::test]
async fn buffered_trigger_returns_a_compaction_and_charges_once() {
    let upstream = StreamUpstream::start([Reply::json(answer().to_string())]).await;
    let dir = tempfile::tempdir().unwrap();
    let config = format!(
        "observability: {{usage: {{usage-statistics-enabled: true}}}}\n{}",
        xai(&upstream)
    );
    let (counts, writer, rt) = configured_quota_runtime(&dir, &config, "xai").await;
    rt.usage_queue().configure(true, &rt.config());
    OWNER_RESULTS.with_borrow_mut(|probe| *probe = Some(Vec::new()));
    let (status, kind, body) = post(&rt, trigger(false)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(kind, "application/json");
    let result: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(result["object"], "response.compaction");
    assert_compaction(&result);
    assert_usage(&result);
    assert_eq!(upstream.requests(), 1);
    assert_compact_requests(&upstream, 1);
    rt.tasks.close();
    rt.tasks.wait().await;
    let results = OWNER_RESULTS.with_borrow_mut(|probe| probe.take().unwrap());
    assert!(matches!(&results[..], [(true, Selected::Success)]), "{results:?}");
    let records = rt.usage_queue().pop_oldest(2);
    assert_eq!(records.len(), 1);
    let record: Value = serde_json::from_slice(&records[0]).unwrap();
    assert_eq!(record["tokens"]["total_tokens"], 7);
    assert_eq!(record["failed"], false);
    assert_seven_tokens_are_saved(&counts, writer).await;
}

#[tokio::test]
async fn streamed_trigger_returns_a_replayable_compaction() {
    let next = json!({"type":"response.completed","response":{"id":"resp_next","object":"response",
        "model":MODEL,"status":"completed","output":[]}});
    let mut compact = answer();
    compact["output"]
        .as_array_mut()
        .unwrap()
        .insert(0, json!({"type":"message","role":"assistant"}));
    let upstream = StreamUpstream::start([
        Reply::json(compact.to_string()),
        Reply::sse(format!("data: {next}\n\n")),
    ])
    .await;
    let rt = crate::testing::runtime(&format!("access: {{api-keys: [demo-key]}}\n{}", xai(&upstream))).await;
    let (status, kind, body) = post(&rt, trigger(true)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(kind, "text/event-stream");
    let events: Vec<Value> = body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|data| serde_json::from_str(data).unwrap())
        .collect();
    let names: Vec<_> = events.iter().map(|event| event["type"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "response.created",
            "response.in_progress",
            "response.output_item.added",
            "response.output_item.done",
            "response.completed"
        ]
    );
    let done = &events[4]["response"];
    assert_eq!(done["object"], "response");
    assert_compaction(done);
    assert_usage(done);
    let item = &done["output"][0];
    assert_eq!(&events[3]["item"], item);
    let (status, _, body) = post(
        &rt,
        json!({"model":MODEL,"input":[item,{"role":"user","content":"continue"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(upstream.requests(), 2);
    assert_compact_requests(&upstream, 1);
    let sent = &upstream.captured()[1];
    assert_eq!(sent.path, "/v1/responses");
    let sent: Value = serde_json::from_slice(&sent.body).unwrap();
    assert_eq!(sent["input"][0]["type"], "compaction");
    assert_eq!(sent["input"][0]["encrypted_content"], item["encrypted_content"]);
}

#[tokio::test]
async fn trigger_rejects_an_answer_without_a_compaction_item() {
    let mut empty = answer();
    empty["output"] = json!([]);
    let other = json!({"output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"not a compaction"}]}]});
    let upstream = StreamUpstream::start([Reply::json(empty.to_string()), Reply::json(other.to_string())]).await;
    let dir = tempfile::tempdir().unwrap();
    let (counts, writer, rt) = configured_quota_runtime(&dir, &xai(&upstream), "xai").await;
    for stream in [false, true] {
        let (status, _, body) = post(&rt, trigger(stream)).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        assert!(
            !body.contains("encrypted_content") && !body.contains("not a compaction"),
            "{body}"
        );
    }
    assert_eq!(upstream.requests(), 2);
    assert_compact_requests(&upstream, 2);
    rt.tasks.close();
    rt.tasks.wait().await;
    assert_seven_tokens_are_saved(&counts, writer).await;
}

#[tokio::test]
async fn trigger_handles_a_missing_endpoint_like_a_compact_call() {
    let upstream = StreamUpstream::start([Reply::status(404, "application/json", super::BOOM)]).await;
    let rt = crate::testing::runtime(&format!("access: {{api-keys: [demo-key]}}\n{}", xai(&upstream))).await;
    OWNER_RESULTS.with_borrow_mut(|probe| *probe = Some(Vec::new()));
    let (status, _, body) = post(&rt, trigger(true)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(upstream.requests(), 1);
    assert_compact_requests(&upstream, 1);
    let results = OWNER_RESULTS.with_borrow_mut(|probe| probe.take().unwrap());
    assert!(matches!(&results[..], [(true, Selected::Neutral(_))]), "{results:?}");
}
