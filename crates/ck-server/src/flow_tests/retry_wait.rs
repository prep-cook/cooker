//! `Retry-After` on an upstream's 429 that no other account can take over.

use std::net::SocketAddr;

use axum::http::{HeaderMap, HeaderValue, header::RETRY_AFTER};
use tokio::io::AsyncWriteExt as _;

use super::stream_upstream::{Reply, StreamUpstream};
use super::{BOOM, head, response_text, serving};
use crate::flow::attempts::retry_no_later;

/// Chat and Claude Messages; one body serves both.
const PATHS: [&str; 2] = ["/v1/chat/completions", "/v1/messages"];

fn limited(seconds: u64) -> Reply {
    Reply::status(429, "application/json", BOOM).header("retry-after", &seconds.to_string())
}

/// A service over one account per upstream, tried in order; `a/` and `b/` pin one.
async fn pool(upstreams: &[&StreamUpstream], retry: &str) -> SocketAddr {
    let mut text = String::from("api-keys:\n  openai-compatibility:\n");
    for (name, upstream) in ["a", "b"].iter().zip(upstreams) {
        text.push_str(&format!(
            "    - {{name: up-{name}, prefix: {name}, base-url: '{}/v1', keys: [{{api-key: key-{name}}}], models: [{{name: up-model}}]}}\n",
            upstream.url()
        ));
    }
    text.push_str(&format!("routing:\n  providers: {{order: [up-a, up-b]}}\n{retry}"));
    serving(&text).await.1
}

/// The status and `Retry-After` of the answer to one request for `model`.
async fn ask(addr: SocketAddr, path: &str, model: &str) -> (u16, Option<u64>) {
    let body = format!(r#"{{"model":"{model}","max_tokens":16,"messages":[{{"role":"user","content":"hi"}}]}}"#);
    let head = head(&body).replacen(PATHS[0], path, 1);
    let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
    client.write_all(format!("{head}{body}").as_bytes()).await.unwrap();
    let reply = response_text(&mut client).await;
    let (head, _) = reply.split_once("\r\n\r\n").unwrap();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    let wait = (head.lines().filter_map(|line| line.split_once(": ")))
        .find(|(name, _)| name.eq_ignore_ascii_case("retry-after"))
        .map(|(_, value)| value.parse().unwrap());
    (status, wait)
}

/// A 429 naming a reset of `seconds`, less what the test itself took.
#[track_caller]
fn assert_wait((status, wait): (u16, Option<u64>), seconds: u64) {
    assert_eq!(status, 429);
    assert!(
        wait.is_some_and(|wait| (seconds - 5..=seconds).contains(&wait)),
        "{wait:?} for {seconds}"
    );
}

#[tokio::test]
async fn the_last_429_names_the_earliest_recovery_of_the_pool() {
    for path in PATHS {
        let a = StreamUpstream::start([limited(20)]).await;
        let b = StreamUpstream::start([limited(60)]).await;
        let addr = pool(&[&a, &b], "").await;
        assert_wait(ask(addr, path, "up-model").await, 20);
        // Selection alone refuses the next request, with the same figure.
        assert_wait(ask(addr, path, "up-model").await, 20);
        assert_eq!((a.requests(), b.requests()), (1, 1), "{path}");
    }
}

#[tokio::test]
async fn a_single_account_passes_on_its_reset() {
    for path in PATHS {
        let a = StreamUpstream::start([limited(30)]).await;
        let addr = pool(&[&a], "").await;
        assert_wait(ask(addr, path, "up-model").await, 30);
    }
}

#[tokio::test]
async fn a_pinned_account_names_its_own_recovery() {
    for path in PATHS {
        let a = StreamUpstream::start([limited(20)]).await;
        let b = StreamUpstream::start([limited(60)]).await;
        let addr = pool(&[&a, &b], "").await;
        assert_wait(ask(addr, path, "a/up-model").await, 20);
        assert_wait(ask(addr, path, "b/up-model").await, 60);
    }
}

#[tokio::test]
async fn a_last_error_that_is_not_a_429_names_no_wait() {
    for path in PATHS {
        let a = StreamUpstream::start([limited(20)]).await;
        let b = StreamUpstream::start([Reply::status(500, "application/json", BOOM)]).await;
        let addr = pool(&[&a, &b], "").await;
        assert_eq!(ask(addr, path, "up-model").await, (500, None), "{path}");
    }
}

#[tokio::test]
async fn a_429_with_another_account_ready_names_no_wait() {
    for path in PATHS {
        let a = StreamUpstream::start([limited(20)]).await;
        let b = StreamUpstream::start([]).await;
        let addr = pool(&[&a, &b], "  retry:\n    max-retry-credentials: 1\n").await;
        assert_eq!(ask(addr, path, "up-model").await, (429, None), "{path}");
    }
}

/// A direct error arrives with the upstream's own header already on the answer.
#[test]
fn an_upstreams_figure_gives_way_only_to_an_earlier_one() {
    for (theirs, want) in [
        (None, "20"),
        (Some("60"), "20"),
        (Some("5"), "5"),
        (Some("Wed, 21 Oct 2099 07:28:00 GMT"), "Wed, 21 Oct 2099 07:28:00 GMT"),
    ] {
        let mut headers = HeaderMap::new();
        if let Some(theirs) = theirs {
            headers.insert(RETRY_AFTER, HeaderValue::from_static(theirs));
        }
        retry_no_later(&mut headers, 20);
        let sent: Vec<_> = headers.get_all(RETRY_AFTER).iter().collect();
        assert_eq!(sent, [want], "{theirs:?}");
    }
}
