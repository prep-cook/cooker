//! The stream pool keeps finished HTTP answers only when they can be resumed or retrieved.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::stream_upstream::{Reply, StreamUpstream};
use super::*;

const ID: &str = "x-ck-stream-id";
const CURSOR: &str = "x-ck-stream-cursor";
const CHAT_JSON: &str = r#"{"id":"chat_1","object":"chat.completion","created":1,"model":"up-model","choices":[{"index":0,"message":{"role":"assistant","content":"answer"},"finish_reason":"stop"}]}"#;
pub(super) const CHAT_SSE: &str = concat!(
    "data: {\"id\":\"chat_1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"up-model\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"answer\"},\"finish_reason\":\"stop\"}]}\n\n",
    "data: [DONE]\n\n",
);
const RESPONSES_JSON: &str = r#"{"id":"resp_upstream","object":"response","created_at":1,"model":"up-model","status":"completed","output":[{"type":"message","id":"msg_1","role":"assistant","status":"completed","content":[{"type":"output_text","text":"answer","annotations":[]}]}],"usage":{"input_tokens":2,"output_tokens":3,"total_tokens":5}}"#;

fn responses_sse() -> String {
    let completed: Value = serde_json::from_str(RESPONSES_JSON).unwrap();
    let mut created = completed.clone();
    created["status"] = json!("in_progress");
    created["output"] = json!([]);
    format!(
        "event: response.created\ndata: {}\n\nevent: response.completed\ndata: {}\n\n",
        json!({"type":"response.created","response":created}),
        json!({"type":"response.completed","response":completed}),
    )
}

#[tokio::test]
async fn only_opted_in_http_answers_keep_their_streams_for_replay() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = ck_stream::Config::new(dir.path().join("pool"));
    config.cache_ttl = Duration::from_secs(60);
    let clock = Arc::new(ck_stream::ManualClock::default());
    let store = Store::with_clock(config, clock.clone()).unwrap();
    let chat = json!({"model":"fast","messages":[{"role":"user","content":"hello"}]});
    let mut messages = chat.clone();
    messages["max_tokens"] = json!(32);
    // Responses history has its own retention rule.
    let responses = json!({"model":"fast","input":"hello","store":false});
    let cases = [
        (
            "/v1/chat/completions",
            chat,
            Reply::json(CHAT_JSON),
            Reply::sse(CHAT_SSE),
        ),
        (
            "/v1/responses",
            responses,
            Reply::json(RESPONSES_JSON),
            Reply::sse(responses_sse()),
        ),
        ("/v1/messages", messages, Reply::json(CHAT_JSON), Reply::sse(CHAT_SSE)),
    ];
    let upstream = StreamUpstream::start(cases.iter().flat_map(|(_, _, json, sse)| {
        [json, json, sse, sse].map(|reply| reply.clone().header(ID, "upstream").header(CURSOR, "upstream"))
    }))
    .await;
    let rt = crate::testing::runtime_with_streams(
        &format!(
            "requests: {{passthrough-headers: true}}\napi-keys:\n  openai-compatibility:\n    - {{name: mock, base-url: '{}/v1', keys: [{{api-key: fake-key}}], models: [{{name: up-model, alias: fast}}]}}\n",
            upstream.url(),
        ),
        store,
    )
    .await;
    let app = crate::routes::router(rt.clone());
    let baseline = rt.streams().used_frames();
    for (path, mut body, _, _) in cases {
        for (stream, cursor) in [(false, "v1.b.0"), (true, "v1.e.0")] {
            body["stream"] = json!(stream);
            for asked in [false, true] {
                let mut request = Request::post(path).header(header::CONTENT_TYPE, "application/json");
                if asked {
                    request = request.header(CURSOR, "any-value");
                }
                let (head, body) = receive(&app, request.body(Body::from(body.to_string())).unwrap()).await;
                let label = format!("{path} stream={stream} asked={asked}");
                assert_eq!(head.status, StatusCode::OK, "{label}: {body}");
                wait_for_settlement(&rt).await;
                assert_eq!(head.headers[header::CACHE_CONTROL], "no-store", "{label}");
                assert!(body.contains("\"id\":"), "{label}: {body}");
                assert!(body.contains("answer"), "{label}: {body}");
                let frames = rt.streams().used_frames();
                if !asked {
                    assert_eq!(frames, baseline, "{label}: request and response frames remain");
                    assert!(
                        !head.headers.contains_key(ID) && !head.headers.contains_key(CURSOR),
                        "{label}"
                    );
                    assert!(!body.lines().any(|line| line.starts_with("id:")), "{label}");
                    continue;
                }
                assert!(frames > baseline, "{label}: no frames to resume");
                assert_eq!(head.headers[CURSOR], cursor, "{label}");
                assert_eq!(body.lines().any(|line| line == "id: v1.e.1"), stream, "{label}");
                assert_replay(&app, &rt, &clock, (&head.headers[ID], cursor), &body, &label).await;
                assert_eq!(rt.streams().used_frames(), baseline, "{label}: expired frames remain");
            }
        }
    }
    drop(app);
    rt.finish_shutdown().await.unwrap();
}

async fn assert_replay(
    app: &axum::Router,
    rt: &Runtime,
    clock: &ck_stream::ManualClock,
    (id, cursor): (&axum::http::HeaderValue, &str),
    body: &str,
    label: &str,
) {
    let replay = || {
        Request::get(format!("/v1/streams?after={cursor}"))
            .header(ID, id)
            .body(Body::empty())
            .unwrap()
    };
    let (resumed, output) = receive(app, replay()).await;
    assert_eq!(resumed.status, StatusCode::OK, "{label}: {output}");
    assert_eq!(body, output, "{label}");
    clock.advance(Duration::from_secs(61));
    rt.streams().tick().unwrap();
    assert_eq!(receive(app, replay()).await.0.status, StatusCode::GONE, "{label}");
}

async fn wait_for_settlement(rt: &Runtime) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !rt.tasks.is_empty() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the attempt settles");
}

async fn receive(app: &axum::Router, request: Request<Body>) -> (axum::http::response::Parts, String) {
    let response = app.clone().oneshot(request).await.unwrap();
    let (head, body) = response.into_parts();
    let body = to_bytes(body, 1 << 20).await.unwrap();
    (head, String::from_utf8(body.to_vec()).unwrap())
}
