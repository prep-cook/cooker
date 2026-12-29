use std::{sync::Arc, time::Duration};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request};
use futures_util::StreamExt as _;
use serde_json::Value;
use tokio::sync::Notify;
use tower::ServiceExt as _;

use super::stream_upstream::{Reply, StreamUpstream};
use super::{BODY, REPLY, Runtime};

const POOL_FRAMES: usize = 64;
const MESSAGES: &str = r#"{"model":"fast","max_tokens":32,"messages":[{"role":"user","content":"hello"}]}"#;
const ANSWER: &str = r#"{"id":"msg_test","type":"message","role":"assistant","model":"claude-sonnet-4-5-20250929","content":[{"type":"text","text":"whole answer"}],"stop_reason":"end_turn","usage":{"input_tokens":7,"output_tokens":3}}"#;
const EVENTS: &str = concat!(
    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5-20250929\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":7,\"output_tokens\":1}}}\n\n",
    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"whole answer\"}}\n\n",
    "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":3}}\n\n",
    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
);

async fn service(upstream: &StreamUpstream, slots: u32) -> (Arc<Runtime>, Router) {
    let mut config = ck_stream::Config::from_environment().unwrap();
    config.header_slots = slots;
    config.pool_bytes = Some(POOL_FRAMES * ck_stream::FRAME_BYTES);
    let entries = format!(
        "observability: {{usage: {{usage-statistics-enabled: true}}}}
api-keys:
  claude:
    - {{name: slow, base-url: '{0}', keys: [{{api-key: key-a}}], models: [{{name: claude-sonnet-4-5-20250929, alias: fast}}]}}
  openai-compatibility:
    - {{name: small, base-url: '{0}/v1', keys: [{{api-key: key-b}}], models: [{{name: up-model}}]}}",
        upstream.url()
    );
    let rt = crate::testing::runtime_with_streams(&entries, ck_stream::Store::open(config).unwrap()).await;
    rt.usage_queue().configure(true, &rt.config());
    let app = crate::routes::router(rt.clone());
    (rt, app)
}

async fn post(app: Router, path: &str, body: &str) -> (u16, HeaderMap, String) {
    let request = Request::post(path)
        .header("content-type", "application/json")
        .header("x-ck-stream-cursor", "v1.e.0")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let (parts, body) = app.oneshot(request).await.unwrap().into_parts();
    let bytes = to_bytes(body, 1 << 20).await.unwrap();
    (
        parts.status.as_u16(),
        parts.headers,
        String::from_utf8(bytes.to_vec()).unwrap(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_messages_keep_both_answers_and_usage() {
    let release = [Arc::new(Notify::new()), Arc::new(Notify::new())];
    let replies = [
        Reply::json(ANSWER).pause_reply(release[0].clone()),
        Reply::sse(EVENTS).pause_reply(release[1].clone()),
    ];
    let upstream = StreamUpstream::start(replies.into_iter().chain((0..4097).map(|_| Reply::json(REPLY)))).await;
    let (rt, app) = service(&upstream, 32).await;
    let mut slow = Vec::new();
    for stream in [false, true] {
        let app = app.clone();
        slow.push(tokio::spawn(async move {
            let body = MESSAGES.replace("\"max_tokens\"", &format!("\"stream\":{stream},\"max_tokens\""));
            post(app, "/v1/messages", &body).await
        }));
        tokio::time::timeout(Duration::from_secs(10), upstream.received(usize::from(stream)))
            .await
            .unwrap();
    }
    futures_util::stream::iter(0..4097)
        .for_each_concurrent(4, |_| async {
            let (status, _, body) = post(app.clone(), "/v1/chat/completions", BODY).await;
            assert_eq!(status, 200, "{body}");
        })
        .await;
    rt.usage_queue().pop_oldest(4097);
    for (index, answer) in slow.into_iter().enumerate() {
        release[index].notify_one();
        let (status, _, body) = answer.await.unwrap();
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("whole answer") && body.contains("end_turn"), "{body}");
        assert_eq!(body.contains("message_stop"), index == 1);
        let records = rt.usage_queue().pop_oldest(10);
        assert_eq!(records.len(), 1);
        let record: Value = serde_json::from_slice(&records[0]).unwrap();
        assert_eq!(record["tokens"]["total_tokens"], 10, "{record}");
    }
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn a_store_with_no_free_slots_or_frames_refuses_before_dispatch() {
    let upstream = StreamUpstream::start([Reply::json(REPLY)]).await;
    // The request header, the response header, then the first frame.
    for slots in [1, 2, 3] {
        let (rt, app) = service(&upstream, slots).await;
        let mut waiting = rt.streams.create().unwrap();
        if slots == 3 {
            waiting.append(&vec![0; POOL_FRAMES * ck_stream::FRAME_BYTES]).unwrap();
        }
        for (path, body) in [
            ("/v1/chat/completions", BODY),
            ("/v1/messages", MESSAGES),
            (
                "/v1beta/models/fast:generateContent",
                r#"{"contents":[{"role":"user","parts":[{"text":"hello"}]}]}"#,
            ),
        ] {
            let (status, headers, text) = post(app.clone(), path, body).await;
            assert_eq!(status, 503, "{text}");
            assert_eq!(headers["retry-after"], "1");
            let body: Value = serde_json::from_str(&text).unwrap();
            let code = match path {
                "/v1/messages" => &body["error"]["details"]["error_code"],
                "/v1/chat/completions" => &body["error"]["code"],
                _ => &body["error"]["details"][0]["reason"],
            };
            assert_eq!(code, "server_busy", "{text}");
            assert_eq!(upstream.requests(), 0);
            assert!(rt.usage_queue().pop_oldest(1).is_empty());
            assert_eq!(rt.control.request_ids().live(), 0);
            assert_eq!(rt.store.stats().failure, 0);
        }
        drop(waiting);
        rt.finish_shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_full_store_refuses_before_dispatch() {
    let large = "word ".repeat(12_000);
    let messages = MESSAGES.replace("fast", "up-model");
    let mut failures = Vec::new();
    for (path, small, content) in [
        ("/v1/chat/completions", BODY, "hi"),
        ("/v1/messages", messages.as_str(), "hello"),
        ("/v1/responses", r#"{"model":"up-model","input":"hello"}"#, "hello"),
    ] {
        let big = small.replace(content, &large);
        for body in [small, &big] {
            let upstream = StreamUpstream::start((0..80).map(|_| Reply::json(REPLY))).await;
            let frames = (0..12).chain([POOL_FRAMES]).map(|free| (Some(free), None));
            let metadata = (0..=64).map(|step| (None, Some(step * 512)));
            let mut refused = 0;
            let mut dispatched = 0;
            for (frames, metadata) in frames.chain(metadata) {
                let (rt, app) = service(&upstream, 131_072).await;
                let mut holder = rt.streams.create().unwrap();
                let scratch = frames.filter(|&free| free < POOL_FRAMES).map(|free| {
                    holder
                        .begin_scratch((POOL_FRAMES - free) * ck_stream::FRAME_BYTES)
                        .unwrap()
                });
                let holds = metadata.map(|free| hold_metadata(&rt.streams, free));
                let before = upstream.requests();
                let (status, headers, text) = post(app, path, body).await;
                let sent = upstream.requests() > before;
                if small == body && path == "/v1/chat/completions" && frames == Some(3) {
                    assert!(sent, "{text}");
                    assert_eq!(status, 503, "{text}");
                    assert!(text.contains("stream.storage_exhausted"), "{text}");
                    assert!(!headers.contains_key("retry-after"));
                    assert_eq!(rt.usage_queue().pop_oldest(1).len(), 1);
                    assert_eq!(rt.store.stats().failure, 1);
                }
                if !sent {
                    refused += 1;
                    let facts = (rt.usage_queue().pop_oldest(1).len(), rt.store.stats().failure);
                    let value: Value = serde_json::from_str(&text).unwrap();
                    let code = if path == "/v1/messages" {
                        &value["error"]["details"]["error_code"]
                    } else {
                        &value["error"]["code"]
                    };
                    if status != 503
                        || headers.get("retry-after").is_none_or(|value| value != "1")
                        || code != "server_busy"
                        || facts != (0, 0)
                    {
                        failures.push(format!(
                            "{path} body={} free frames={frames:?} metadata={metadata:?}: status={status} retry={:?} (usage, failures)={facts:?} {text}",
                            body.len(), headers.get("retry-after"),
                        ));
                    }
                } else {
                    dispatched += 1;
                    assert!(!text.contains("server_busy"), "sent upstream: {path} {text}");
                }
                assert_eq!(rt.control.request_ids().live(), 0);
                drop((scratch, holds, holder));
                rt.finish_shutdown().await.unwrap();
            }
            assert!(refused > 0 && dispatched > 0, "{path} body={}", body.len());
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

pub(super) fn hold_metadata(
    store: &ck_stream::Store,
    free: usize,
) -> Vec<(ck_stream::Writer, ck_stream::MetadataPermit)> {
    let limits = store.limits();
    let mut remaining = limits.total_metadata_bytes - free;
    let mut held = Vec::new();
    // The shared budget may be larger than any one exchange can reserve.
    while remaining > 0 {
        let mut writer = store.create().unwrap();
        let bytes = remaining.min(limits.max_metadata_bytes);
        let permit = writer.reserve_metadata(bytes).unwrap();
        held.push((writer, permit));
        remaining -= bytes;
    }
    held
}
