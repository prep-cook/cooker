use std::cell::RefCell;

use axum::extract::{Extension, Request};
use axum::middleware::Next;
use futures_util::TryStreamExt;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::io::StreamReader;

use super::chat_rejection::{assert_durable_seven_token_debit, configured_quota_runtime};
use super::{Arc, AttemptFailure, Duration, Selected};
use crate::observability::api::RequestId;

#[allow(dead_code)]
#[path = "../../../cooker/tests/slice_chat/http.rs"]
mod http;
#[allow(dead_code)]
#[path = "../../../cooker/tests/slice_chat/mock.rs"]
mod mock;

const WAIT: Duration = Duration::from_secs(10);
const PATH: &str = "/v1/responses";
type Fact = (String, u32, Value);
type OwnerResult = (bool, Selected, Option<Fact>);

thread_local! {
    static OWNER: RefCell<Option<mpsc::UnboundedSender<OwnerResult>>> = const { RefCell::new(None) };
}

pub(in crate::flow) fn observe(reported: bool, outcome: &Selected, fact: Option<(&str, u32, AttemptFailure)>) {
    OWNER.with_borrow(|owner| {
        if let Some(owner) = owner {
            let fact = fact.map(|(id, ordinal, proof)| (id.to_owned(), ordinal, serde_json::to_value(proof).unwrap()));
            owner.send((reported, outcome.clone(), fact)).unwrap();
        }
    });
}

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
async fn accepted_native_protocol_error_reaches_committed_lease() {
    let upstream = mock::Mock::start(vec![protocol_error()]);
    let entries = format!(
        "responses: {{native-continuation-exclude: ['*']}}\napi-keys:\n  openai-compatibility:\n    - {{name: up-a, base-url: '{}', keys: [{{api-key: sk-mock-a}}], models: [{{name: model-a, alias: fast}}]}}\n",
        upstream.base_url()
    );
    let dir = tempfile::tempdir().unwrap();
    let (file, seed, writer, rt) = configured_quota_runtime(&dir, &entries, "up-a").await;
    assert!(rt.observation.get().is_none());

    let correlation = Arc::new(std::sync::OnceLock::new());
    let request_id = correlation.clone();
    let app = crate::routes::router(rt.clone()).layer(axum::middleware::from_fn(
        move |Extension(id): Extension<RequestId>, request: Request, next: Next| {
            let request_id = request_id.clone();
            async move {
                request_id.set(id.0).unwrap();
                next.run(request).await
            }
        },
    ));
    let app = crate::observability::api::router(&rt, app);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(axum::serve(listener, app).into_future());
    let (owner, mut results) = mpsc::unbounded_channel();
    OWNER.with_borrow_mut(|probe| *probe = Some(owner));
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
    assert_durable_seven_token_debit(&file, &seed, writer).await;
    server.abort();

    let (reported, outcome, fact) = tokio::time::timeout(WAIT, results.recv()).await.unwrap().unwrap();
    OWNER.with_borrow_mut(|probe| *probe = None);
    assert!(
        reported && matches!(outcome, Selected::Failure(ref failure) if failure.status == 502),
        "{outcome:?}"
    );
    assert!(results.try_recv().is_err(), "duplicate Lease result");
    let (id, ordinal, proof) = fact.expect(
        "missing accepted native protocol fact at Lease::note (wire, single upstream and durable debit passed)",
    );
    assert_eq!(&id, correlation.get().unwrap());
    assert_eq!(uuid::Uuid::parse_str(&id).unwrap().get_version_num(), 7);
    assert_eq!(ordinal, 1);
    assert_eq!(
        proof,
        json!({"origin":"provider","phase":"after_acceptance","terminal":"protocol-error"})
    );
}
