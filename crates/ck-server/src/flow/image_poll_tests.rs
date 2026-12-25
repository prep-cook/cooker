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
