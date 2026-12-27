use futures_util::TryStreamExt;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio_util::io::StreamReader;

use super::chat_rejection::{assert_seven_tokens_are_saved, configured_quota_runtime};
use super::{Duration, OWNER_RESULTS, Selected};
use crate::testing::mock;

const WAIT: Duration = Duration::from_secs(10);
const PATH: &str = "/v1/responses";

// The accepted native fixture from slice_route/responses.rs, with usage before the held explicit error.
fn protocol_error() -> mock::Reply {
    let mut response = json!({"id":"resp_upstream_private","object":"response","created_at":1,
        "status":"in_progress","model":"model-a","output":[]});
    let created = json!({"type":"response.created","response":response});
    response["usage"] = json!({"input_tokens":2,"output_tokens":5,"total_tokens":7});
    let events = [
        created,
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg_native","type":"message","status":"in_progress","role":"assistant","content":[]}}),
        json!({"type":"response.content_part.added","output_index":0,"item_id":"msg_native","content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
        json!({"type":"response.output_text.delta","output_index":0,"item_id":"msg_native","content_index":0,"delta":"answer"}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"id":"msg_native","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"answer","annotations":[]}]}}),
        json!({"type":"response.in_progress","response":response}),
        json!({"type":"error"}),
    ];
    mock::Reply::Sse {
        events: events.iter().map(Value::to_string).collect(),
        hold_before: Some(events.len() - 1),
        truncate: false,
    }
}

async fn inspect_client(reply: wreq::Response, upstream: &mock::Mock) {
    assert_eq!(reply.status().as_u16(), 200);
    let mut lines = BufReader::new(StreamReader::new(reply.bytes_stream().map_err(std::io::Error::other))).lines();
    let mut released = false;
    let mut terminals = Vec::new();
    while let Some(line) = lines.next_line().await.unwrap() {
        let Some(data) = line.strip_prefix("data: ") else {
            continue;
        };
        let event: Value = serde_json::from_str(data).unwrap();
        match event["type"].as_str() {
            Some("response.output_text.delta") if !released && event["delta"] != "" => {
                assert_eq!(event["delta"], "answer");
                assert!(terminals.is_empty());
                upstream.release();
                released = true;
            }
            Some("error" | "response.failed") => {
                assert!(released);
                terminals.push(event);
            }
            Some("response.completed" | "response.incomplete") => panic!("unexpected terminal: {event}"),
            _ => (),
        }
    }
    assert!(released, "no nonempty content before the provider error");
    let [error, failed] = terminals.as_slice() else {
        panic!("unexpected terminal wire: {terminals:?}");
    };
    let sequence = error["sequence_number"].as_u64().unwrap();
    assert_eq!(
        *error,
        json!({"type":"error","sequence_number":sequence,"code":"server_error","message":"Response failed","param":null})
    );
    assert_eq!(failed["type"], "response.failed");
    assert_eq!(failed["sequence_number"], sequence + 1);
    assert_eq!(failed["response"]["status"], "failed");
    assert_eq!(
        failed["response"]["error"],
        json!({"code":"server_error","message":"Response failed"})
    );
}

#[tokio::test]
async fn an_accepted_native_streams_protocol_error_fails_its_lease_once() {
    let upstream = mock::Mock::start(vec![protocol_error()]);
    let entries = format!(
        "responses: {{native-continuation-exclude: ['*']}}\napi-keys:\n  openai-compatibility:\n    - {{name: up-a, base-url: '{}', keys: [{{api-key: sk-mock-a}}], models: [{{name: model-a, alias: fast}}]}}\n",
        upstream.base_url()
    );
    let dir = tempfile::tempdir().unwrap();
    let (counts, writer, rt) = configured_quota_runtime(&dir, &entries, "up-a").await;
    assert!(rt.observation.get().is_none());

    let app = crate::observability::api::router(&rt, crate::routes::router(rt.clone()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(axum::serve(listener, app).into_future());
    OWNER_RESULTS.with_borrow_mut(|probe| *probe = Some(Vec::new()));
    let reply = wreq::Client::new()
        .post(format!("http://{addr}{PATH}"))
        .bearer_auth("demo-key")
        .json(&json!({"model":"fast","input":"stream","stream":true}))
        .timeout(WAIT)
        .send()
        .await
        .unwrap();
    inspect_client(reply, &upstream).await;
    let seen = upstream.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, PATH);
    assert_seven_tokens_are_saved(&counts, writer).await;
    // The attempt reports its lease after the settlement the client waited for.
    tokio::time::timeout(WAIT, async {
        while !rt.tasks.is_empty() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the attempt ends");
    server.abort();

    let results = OWNER_RESULTS.with_borrow_mut(|probe| probe.take().unwrap());
    assert!(
        matches!(&results[..], [(true, Selected::Failure(failure))] if failure.status == 502),
        "{results:?}"
    );
}
