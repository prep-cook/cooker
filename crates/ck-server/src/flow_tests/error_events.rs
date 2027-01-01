//! What a running request publishes to `errors` subscribers.

use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::Request;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::chat_rejection::{charged_chat_reply, configured_quota_runtime};
use super::stream_upstream::{Reply, StreamUpstream};
use super::{BODY, BOOM, Runtime, two_entries};
use crate::observability::usage::Subscription;

const REFUSED: &str = r#"{"error":{"message":"refused","type":"invalid_request_error"}}"#;

struct Watched {
    _dir: tempfile::TempDir,
    writer: ck_quota::Writer,
    rt: Arc<Runtime>,
    errors: Subscription,
}

/// A runtime that tries `a`, then `b`, with a subscriber to `errors`.
async fn watched(a: &StreamUpstream, b: &StreamUpstream) -> Watched {
    watched_with(&two_entries(&a.url(), &b.url()), "up-a, up-b").await
}

async fn watched_with(entries: &str, order: &str) -> Watched {
    let dir = tempfile::tempdir().unwrap();
    let (_, writer, rt) = configured_quota_runtime(&dir, entries, order).await;
    rt.usage_queue().configure(true, &rt.config());
    let errors = rt.usage_queue().subscribe_errors();
    Watched {
        _dir: dir,
        writer,
        rt,
        errors,
    }
}

impl Watched {
    async fn post(&self, path: &str, body: &'static str) -> (u16, Value) {
        let request = Request::post(path)
            .header("authorization", "Bearer demo-key")
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let response = crate::routes::router(self.rt.clone()).oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    fn event(&mut self) -> Option<Value> {
        let event = self.errors.messages.try_recv().ok()?;
        Some(serde_json::from_slice(&event).unwrap())
    }
}

/// The attempt waits for its response headers when its client cancels it, or shutdown begins.
#[tokio::test]
async fn an_attempt_its_owner_ended_publishes_nothing() {
    for shutdown in [false, true] {
        let a = StreamUpstream::start([
            Reply::json("{}").pause_reply(Arc::default()),
            Reply::status(400, "application/json", REFUSED),
        ])
        .await;
        let b = StreamUpstream::start([]).await;
        let mut w = watched(&a, &b).await;
        let held = r#"{"model":"up-model","input":"held","background":true}"#;
        let (status, queued) = w.post("/v1/responses", held).await;
        assert_eq!((status, &queued["status"]), (200, &json!("queued")), "{queued}");
        tokio::time::timeout(Duration::from_secs(10), a.received(0))
            .await
            .unwrap();
        if shutdown {
            w.rt.begin_shutdown();
        } else {
            let path = format!("/v1/responses/{}/cancel", queued["id"].as_str().unwrap());
            assert_eq!(w.post(&path, "").await.1["status"], "cancelled");
        }
        // The request gives back its slot after its lease.
        tokio::time::timeout(Duration::from_secs(10), async {
            while w.rt.control.request_ids().live() != 0 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("the request ends");
        assert_eq!(w.event(), None, "shutdown: {shutdown}");
        let stats = w.rt.store.stats();
        assert_eq!((stats.cancelled, stats.failure), (1, 0), "shutdown: {shutdown}");
        let failed = |rt: &Runtime| -> u64 {
            let credentials = rt.store.snapshot();
            credentials.iter().map(|c| rt.store.activity(&c.id).failed).sum()
        };
        assert_eq!(failed(&w.rt), 0, "shutdown: {shutdown}");
        if !shutdown {
            assert_eq!(w.post("/v1/chat/completions", BODY).await.0, 400);
            assert_eq!(w.event().expect("a real failure's event")["body"], REFUSED);
            assert_eq!((w.event(), failed(&w.rt)), (None, 1));
        }
        w.writer.shutdown().await.unwrap();
    }
}

/// One credential serves the alias with two models: the first one's failure is noted while
/// the lease goes on to the second.
#[tokio::test]
async fn a_failed_model_publishes_before_its_credentials_next_model_answers() {
    let up = StreamUpstream::start([
        Reply::status(500, "application/json", BOOM),
        Reply::json(charged_chat_reply()),
    ])
    .await;
    let entries = format!(
        "api-keys:\n  openai-compatibility:\n    - {{name: up-a, base-url: '{}/v1', keys: [{{api-key: key-a}}], models: [{{name: m1, alias: up-model}}, {{name: m2, alias: up-model}}]}}\n",
        up.url()
    );
    let mut w = watched_with(&entries, "up-a").await;
    assert_eq!(w.post("/v1/chat/completions", BODY).await.0, 200);
    let event = w.event().expect("the first model's event");
    assert_eq!((&event["status_code"], &event["body"]), (&json!(500), &json!(BOOM)));
    assert_eq!((w.event(), up.requests()), (None, 2));
    w.writer.shutdown().await.unwrap();
}

/// `Retry-After` names a moment past the last date a timestamp can hold.
#[tokio::test]
async fn an_event_leaves_out_a_time_it_cannot_represent() {
    let after = "10000000000000";
    let a = StreamUpstream::start([Reply::status(429, "application/json", BOOM).header("retry-after", after)]).await;
    let b = StreamUpstream::start([Reply::json(charged_chat_reply())]).await;
    let mut w = watched(&a, &b).await;
    assert_eq!(w.post("/v1/chat/completions", BODY).await.0, 200, "failover answers");
    let event = w.event().expect("the 429's event");
    assert_eq!((&event["status_code"], &event["body"]), (&json!(429), &json!(BOOM)));
    let status = &event["auth_status"];
    assert_eq!(status["quota"], json!({"exceeded": true, "reason": "quota"}), "{event}");
    assert!(status["next_retry_after"].is_string(), "{event}");
    assert_eq!((a.requests(), b.requests()), (1, 1));
    w.writer.shutdown().await.unwrap();
}

const STREAM_CHAT: &str = r#"{"model":"up-model","stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
const INVALID_BOUNDARY: &str = "Invalid boundary input";

async fn watched_one(up: &StreamUpstream, rule: &str) -> Watched {
    let entries = format!(
        "api-keys:\n  openai-compatibility:\n    - {{name: up-a, base-url: '{}/v1', keys: [{{api-key: key-a}}], models: [{{name: up-model}}]{rule}}}\n",
        up.url()
    );
    watched_with(&entries, "up-a").await
}

#[tokio::test]
async fn unreadable_answers_fail_without_cooling_the_account() {
    let path = "/v1/chat/completions";
    let rule =
        ", request-scoped-errors: [{status: 502, match: ['Invalid boundary input'], action: continue-and-cooldown}]";
    for (reply, request, rule) in [
        (Reply::json("!"), BODY, ""),
        (Reply::sse("data: !\n\n"), STREAM_CHAT, ""),
        (Reply::sse("data: !\n\n"), STREAM_CHAT, rule),
    ] {
        let up = StreamUpstream::start([reply, Reply::json(charged_chat_reply())]).await;
        let mut w = watched_one(&up, rule).await;
        let (status, failed) = w.post(path, request).await;
        assert_eq!((status, &failed["error"]["message"]), (502, &json!(INVALID_BOUNDARY)));
        let event = w.event().expect("the failed attempt's event");
        assert_eq!(
            (&event["status_code"], &event["body"]),
            (&json!(502), &json!(INVALID_BOUNDARY))
        );
        let credential = &w.rt.store.snapshot()[0];
        let activity = w.rt.store.activity(&credential.id);
        assert_eq!(
            (activity.success, activity.failed, w.rt.store.stats().failure),
            (0, 1, 1)
        );
        let (status, answer) = w.post(path, BODY).await;
        assert_eq!(status, 200, "{answer}");
        assert_eq!(up.requests(), 2);
        assert_eq!(event["auth_status"]["unavailable"], false);
        w.writer.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn upstream_errors_and_early_eof_keep_their_cooldowns() {
    let path = "/v1/chat/completions";
    for (reply, request, expected) in [
        (Reply::status(500, "application/json", BOOM), BODY, 500),
        (
            Reply::sse(
                "event: error\ndata: {\"error\":{\"type\":\"server_error\",\"message\":\"upstream failure\"}}\n\n",
            ),
            STREAM_CHAT,
            502,
        ),
        (Reply::sse(""), STREAM_CHAT, 502),
    ] {
        let up = StreamUpstream::start([reply]).await;
        let w = watched_one(&up, "").await;
        assert_eq!(w.post(path, request).await.0, expected);
        let (status, answer) = w.post(path, BODY).await;
        assert_eq!(status, 503, "{answer}");
        assert_eq!(up.requests(), 1);
        w.writer.shutdown().await.unwrap();
    }
}
