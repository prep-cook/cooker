use super::super::tests::{publish, serving, stream_upstream};
use std::{net::SocketAddr, time::Duration};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::sync::oneshot;

const CREATE: &str = "POST /v1/images/generations";
const POLL: &str = "GET /v1/images/img_1";
const KEY: &str = "owner-key";
const JOB: &str = r#"{"request_id":"img_1"}"#;
const RESULT: &str = r#"{"data":[{"b64_json":"AAEC"}],"usage":{"total_tokens":7}}"#;
const BODY: &str = r#"{"model":"grok-imagine-image","prompt":"a cat","deferred":true}"#;

fn accounts(a: &str, b: &str) -> String {
    format!(
        "api-keys:\n  xai:\n    - {{name: first, base-url: '{a}/v1', keys: [{{api-key: key-a}}], models: [{{name: grok-imagine-image}}]}}\n    - {{name: second, base-url: '{b}/v1', keys: [{{api-key: key-b}}], models: [{{name: grok-imagine-image}}]}}\n"
    )
}

async fn send(addr: SocketAddr, route: &str, body: &str) -> TcpStream {
    let mut socket = TcpStream::connect(addr).await.unwrap();
    let request = format!(
        "{route} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {KEY}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    );
    socket.write_all(request.as_bytes()).await.unwrap();
    socket
}

async fn receive(mut socket: TcpStream) -> String {
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(10), socket.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    response
}

#[derive(Clone, Copy, Debug)]
enum Refusal {
    Caller,
    Credential,
    Disabled,
    Rebound,
}

#[tokio::test]
async fn deferred_image_poll_rechecks_caller_credential_and_job_at_send() {
    for refusal in [
        Refusal::Caller,
        Refusal::Credential,
        Refusal::Disabled,
        Refusal::Rebound,
    ] {
        let a = stream_upstream::StreamUpstream::start([
            stream_upstream::Reply::json(JOB),
            stream_upstream::Reply::json(RESULT),
        ])
        .await;
        let b = stream_upstream::StreamUpstream::start([stream_upstream::Reply::json(JOB)]).await;
        let accounts = accounts(&a.url(), &b.url());
        let keys = format!("access: {{api-keys: [{KEY}, other-key]}}\n");
        let first = "routing: {providers: {order: [first, second]}}\n";
        let (rt, addr, server) = serving(&format!("{accounts}{keys}{first}")).await;
        let created = receive(send(addr, CREATE, BODY).await).await;
        assert!(created.contains(" 200 ") && created.contains(JOB), "{created}");
        assert_eq!((a.requests(), b.requests()), (1, 0));
        let (ready, selected) = oneshot::channel();
        let (resume, release) = oneshot::channel();
        *rt.before_dispatch.lock().unwrap() = Some(crate::testing::DispatchGate { ready, release });
        let poll = send(addr, POLL, "").await;
        tokio::time::timeout(Duration::from_secs(10), selected)
            .await
            .unwrap()
            .unwrap();
        match refusal {
            Refusal::Caller => publish(&rt, &format!("{accounts}{first}access: {{api-keys: [other-key]}}\n")),
            Refusal::Credential => {
                let current = rt.store.snapshot();
                let kept = current
                    .into_iter()
                    .filter(|c| c.attributes.get("api_key").is_some_and(|k| k == "key-b"));
                rt.store.reconcile(kept.map(|c| (*c).clone()).collect());
            }
            Refusal::Disabled => publish(
                &rt,
                &format!("{accounts}{keys}{first}multimedia: {{disable-image-generation: true}}\n"),
            ),
            Refusal::Rebound => {
                publish(
                    &rt,
                    &format!("{accounts}{keys}routing: {{providers: {{order: [second, first]}}}}\n"),
                );
                let created = receive(send(addr, CREATE, BODY).await).await;
                assert!(created.contains(" 200 ") && created.contains(JOB), "{created}");
                assert_eq!((a.requests(), b.requests()), (1, 1));
            }
        }
        resume.send(()).unwrap();
        let response = receive(poll).await;
        let status = if matches!(refusal, Refusal::Rebound) {
            " 404 "
        } else {
            " 503 "
        };
        assert!(
            response.starts_with(&format!("HTTP/1.1{status}")),
            "{refusal:?}: {response}"
        );
        assert_eq!(
            (a.requests(), b.requests()),
            (1, usize::from(matches!(refusal, Refusal::Rebound))),
            "{refusal:?}"
        );
        server.abort();
        let _ = server.await;
        rt.finish_shutdown().await.unwrap();
    }
}

const VIDEO_CREATE: &str = "POST /v1/videos/generations";
const VIDEO_BODY: &str = r#"{"model":"grok-imagine-video","prompt":"waves"}"#;
const VIDEO_JOB: &str = r#"{"request_id":"vid_1"}"#;
const VIDEO_POLL: &str = "GET /v1/videos/vid_1";
const VIDEO_CONTENT: &str = "GET /v1/videos/vid_1/content";
const FIRST: &str = "routing: {providers: {order: [first, second]}}\n";

#[tokio::test]
async fn media_jobs_do_not_fail_over_after_submission() {
    use std::sync::Arc;
    use stream_upstream::{Reply, StreamUpstream};
    use tokio::sync::Notify;

    for (route, body, job, model) in [
        (CREATE, BODY, JOB, "grok-imagine-image"),
        (VIDEO_CREATE, VIDEO_BODY, VIDEO_JOB, "grok-imagine-video"),
    ] {
        for (reply, status, message) in [
            (
                Reply::json(job).pause_reply(Arc::new(Notify::new())),
                504,
                "upstream sent no response headers in time",
            ),
            (
                Reply::json(job).first_byte_after(Duration::from_secs(3)),
                504,
                "upstream stream idle timeout",
            ),
            (Reply::reset(), 500, "upstream request failed"),
            (
                Reply::json(job).short_by(1).cut_after(2),
                500,
                "upstream request failed",
            ),
        ] {
            let first = StreamUpstream::start([reply]).await;
            let second = StreamUpstream::start([Reply::json(job)]).await;
            let accounts = accounts(&first.url(), &second.url()).replace("grok-imagine-image", model);
            let cfg = format!(
                "{accounts}{FIRST}access: {{api-keys: [{KEY}]}}\nrequests: {{upstream-timeouts: {{header-seconds: 1, idle-seconds: 1}}}}\n"
            );
            let (rt, addr, server) = serving(&cfg).await;
            let response = receive(send(addr, route, body).await).await;
            assert_eq!(first.captured().len(), 1, "{route}: {response}");
            assert_eq!(second.requests(), 0, "{route}: {response}");
            assert!(
                response.starts_with(&format!("HTTP/1.1 {status} ")),
                "{route}: {response}"
            );
            assert!(response.contains(message), "{route}: {response}");
            server.abort();
            rt.finish_shutdown().await.unwrap();
        }
    }
}

#[tokio::test]
async fn media_jobs_fail_over_after_error_statuses() {
    use stream_upstream::{Reply, StreamUpstream};

    for (route, body, job, model) in [
        (CREATE, BODY, JOB, "grok-imagine-image"),
        (VIDEO_CREATE, VIDEO_BODY, VIDEO_JOB, "grok-imagine-video"),
    ] {
        for status in [429, 402, 403, 500] {
            let first = StreamUpstream::start([Reply::status(status, "application/json", "{}")]).await;
            let second = StreamUpstream::start([Reply::json(job)]).await;
            let accounts = accounts(&first.url(), &second.url()).replace("grok-imagine-image", model);
            let (rt, addr, server) = serving(&format!("{accounts}{FIRST}access: {{api-keys: [{KEY}]}}\n")).await;
            let response = receive(send(addr, route, body).await).await;
            assert!(
                response.starts_with("HTTP/1.1 200 ") && response.contains(job),
                "{status}: {route}: {response}"
            );
            assert_eq!((first.requests(), second.requests()), (1, 1), "{status}: {route}");
            server.abort();
            rt.finish_shutdown().await.unwrap();
        }
    }
}

#[tokio::test]
async fn media_jobs_refresh_the_same_account_after_401() {
    use serde_json::json;
    use stream_upstream::{Reply, StreamUpstream};

    for (route, body, job) in [(CREATE, BODY, JOB), (VIDEO_CREATE, VIDEO_BODY, VIDEO_JOB)] {
        let first = StreamUpstream::start([Reply::status(401, "application/json", "{}"), Reply::json(job)]).await;
        let tokens = StreamUpstream::start([Reply::json(
            r#"{"access_token":"new-access","refresh_token":"new-refresh","expires_in":3600}"#,
        )])
        .await;
        let (rt, addr, server) = serving(&format!("access: {{api-keys: [{KEY}]}}\n")).await;
        let db = rt.store.credential_backend();
        let credential = json!({
            "type": "xai",
            "access_token": "old-access",
            "refresh_token": "old-refresh",
            "base_url": format!("{}/v1", first.url()),
            "token_endpoint": format!("{}/token", tokens.url()),
        });
        db.save(&db.auth_dir().join("xai.json"), credential.to_string().as_bytes())
            .unwrap();
        let next = db.scan(&rt.config()).unwrap();
        rt.store.reconcile_scanned(next.credentials, &next.read);

        let response = receive(send(addr, route, body).await).await;
        assert!(
            response.starts_with("HTTP/1.1 200 ") && response.contains(job),
            "{route}: {response}"
        );
        assert_eq!(tokens.requests(), 1);
        let attempts = first.captured();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].header("authorization"), Some("Bearer old-access"));
        assert_eq!(attempts[1].header("authorization"), Some("Bearer new-access"));
        assert_eq!(attempts[0].body, attempts[1].body);
        server.abort();
        rt.finish_shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn media_jobs_stay_after_a_gateway_timeout() {
    use stream_upstream::{Reply, StreamUpstream};

    for (route, body, job, model) in [
        (CREATE, BODY, JOB, "grok-imagine-image"),
        (VIDEO_CREATE, VIDEO_BODY, VIDEO_JOB, "grok-imagine-video"),
    ] {
        for status in [504, 524] {
            let first = StreamUpstream::start([Reply::status(status, "application/json", "{}")]).await;
            let second = StreamUpstream::start([Reply::json(job)]).await;
            let accounts = accounts(&first.url(), &second.url()).replace("grok-imagine-image", model);
            let (rt, addr, server) = serving(&format!("{accounts}{FIRST}access: {{api-keys: [{KEY}]}}\n")).await;
            let response = receive(send(addr, route, body).await).await;
            assert!(!response.starts_with("HTTP/1.1 200 "), "{route} {status}: {response}");
            assert_eq!((first.requests(), second.requests()), (1, 0), "{route} {status}");
            server.abort();
            rt.finish_shutdown().await.unwrap();
        }
    }
}

#[tokio::test]
async fn media_jobs_fail_over_before_submission() {
    use stream_upstream::{Reply, StreamUpstream};

    for (route, body, job, model) in [
        (CREATE, BODY, JOB, "grok-imagine-image"),
        (VIDEO_CREATE, VIDEO_BODY, VIDEO_JOB, "grok-imagine-video"),
    ] {
        for failure in ["refused", "stalled TLS", "refused proxy"] {
            let first = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let connecting = failure == "stalled TLS";
            let scheme = if connecting { "https" } else { "http" };
            let first_url = format!("{scheme}://{}", first.local_addr().unwrap());
            let second = StreamUpstream::start([Reply::json(job)]).await;
            let mut accounts = accounts(&first_url, &second.url()).replace("grok-imagine-image", model);
            if failure == "refused proxy" {
                let key = format!("api-key: key-a, proxy-url: '{first_url}'");
                accounts = accounts
                    .replace(&first_url, "https://upstream.invalid")
                    .replace("api-key: key-a", &key);
            }
            let cfg = format!(
                "{accounts}{FIRST}access: {{api-keys: [{KEY}]}}\nrequests: {{upstream-timeouts: {{header-seconds: 1}}}}\n"
            );
            let (rt, addr, server) = serving(&cfg).await;
            // Refuse TCP, or accept it without completing TLS.
            let _stalled = connecting.then_some(first);
            let response = receive(send(addr, route, body).await).await;
            assert!(response.starts_with("HTTP/1.1 200 "), "{route} {failure}: {response}");
            assert_eq!(second.requests(), 1, "{route} {failure}: {response}");
            server.abort();
            rt.finish_shutdown().await.unwrap();
        }
    }
}

#[tokio::test]
async fn media_jobs_reject_image_rules_that_change_deferred_mode() {
    use stream_upstream::{Reply, StreamUpstream};

    for (body, rule, upstream_body) in [
        (
            BODY,
            "filter: [{models: [{name: grok-imagine-image}], params: [deferred]}]",
            RESULT,
        ),
        (
            r#"{"model":"grok-imagine-image","prompt":"a cat","deferred":false}"#,
            "override: [{models: [{name: grok-imagine-image}], params: {deferred: true}}]",
            JOB,
        ),
    ] {
        let upstream = StreamUpstream::start([Reply::json(upstream_body)]).await;
        let accounts = accounts(&upstream.url(), &upstream.url());
        let cfg = format!("{accounts}{FIRST}access: {{api-keys: [{KEY}]}}\nrequests: {{payload: {{{rule}}}}}\n");
        let (rt, addr, server) = serving(&cfg).await;
        let response = receive(send(addr, CREATE, body).await).await;
        assert!(response.starts_with("HTTP/1.1 400 "), "{response}");
        assert_eq!(upstream.requests(), 0);
        server.abort();
        rt.finish_shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn media_jobs_charge_the_poll_before_a_failed_video_download() {
    use crate::observability::usage_costs::Group;
    use stream_upstream::{Reply, StreamUpstream};

    let files = StreamUpstream::start([Reply::status(404, "text/plain", "file not found")]).await;
    let poll = format!(
        r#"{{"status":"done","video":{{"url":"{}/fixture.mp4","duration":8}},"usage":{{"input_tokens":5,"output_tokens":2}}}}"#,
        files.url()
    );
    let upstream = StreamUpstream::start([Reply::json(VIDEO_JOB), Reply::json(poll.clone()), Reply::json(poll)]).await;
    let accounts = accounts(&upstream.url(), &upstream.url()).replace("grok-imagine-image", "grok-imagine-video");
    let (rt, addr, server) = serving(&format!("{accounts}{FIRST}access: {{api-keys: [{KEY}]}}\n")).await;
    let seen = || {
        let days = chrono::NaiveDate::MIN..=chrono::NaiveDate::MAX;
        let rows = rt.costs.report(days, Group::Model);
        rows.get("grok-imagine-video")
            .map_or((0, 0), |row| (row.input_tokens, row.output_tokens))
    };
    for (route, body, status, usage) in [
        (VIDEO_CREATE, VIDEO_BODY, 200, (0, 0)),
        (VIDEO_CONTENT, "", 404, (5, 2)),
        (VIDEO_POLL, "", 200, (5, 2)),
    ] {
        let response = receive(send(addr, route, body).await).await;
        assert!(
            response.starts_with(&format!("HTTP/1.1 {status} ")),
            "{route}: {response}"
        );
        assert_eq!(seen(), usage, "{route}");
    }
    assert_eq!(files.requests(), 1);
    server.abort();
    rt.finish_shutdown().await.unwrap();
}
