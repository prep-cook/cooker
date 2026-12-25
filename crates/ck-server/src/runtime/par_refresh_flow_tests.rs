//! A request on a stale or refused access token refreshes it and is answered.

use std::time::Duration;

use chrono::TimeDelta;
use ck_provider::exec::{ExecError, FailureScope};
use serde_json::json;
use tokio::task::JoinHandle;

use super::par_refresh_harness::*;

const ID: &str = "claude.json";
const MODEL: &str = "claude-sonnet-4-5-20250929";
const OLD: &str = "Bearer sk-ant-oat-old-fake";
const NEW: &str = "Bearer sk-ant-oat-new-fake";

async fn disk(expires_in: TimeDelta, permits: usize) -> Disk {
    let file = claude_file("sk-ant-oat-old-fake", "claude-ref-A", expires_in);
    Disk::gated(&[(ID, &file)], permits).await
}

/// One client message through the router: its status and body.
async fn request(f: &Disk) -> JoinHandle<(u16, String)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/messages", listener.local_addr().unwrap());
    let app = crate::router(f.rt.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    tokio::spawn(async move {
        let response = wreq::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .post(url)
            .header("authorization", "Bearer client-key")
            .header("content-type", "application/json")
            .body(
                json!({"model": MODEL, "max_tokens": 8,
                    "messages": [{"role": "user", "content": "hi"}]})
                .to_string(),
            )
            .send()
            .await
            .unwrap();
        (response.status().as_u16(), response.text().await.unwrap())
    })
}

fn seen(f: &Disk) -> Vec<String> {
    f.mock.seen.lock().unwrap().clone()
}

/// An expired access token is sent as it is, and the request recovers on the 401.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_with_an_expired_access_token_recovers_on_the_401() {
    let f = disk(-TimeDelta::hours(1), 1000).await;
    let (status, body) = joined(request(&f).await).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(seen(&f), [OLD, NEW]);
    assert_eq!(f.grants().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_refused_with_401_refreshes_once_and_retries() {
    let f = disk(TimeDelta::days(30), 1000).await;
    let (status, body) = joined(request(&f).await).await;
    assert_eq!(
        seen(&f),
        [OLD, NEW],
        "the 401 was not retried with a refreshed token: {status} {body}"
    );
    assert_eq!(f.grants().len(), 1);
    assert_eq!(status, 200, "{body}");
}

/// Go stamps a dispatch right before it executes, after a refresh-and-retry
/// (`tryRefreshAfterUnauthorized`): a request whose token refresh was still running when a
/// 429 was recorded is dispatched after it, so its success clears the cooldown.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dispatch_after_its_refresh_clears_a_cooldown_recorded_meanwhile() {
    let f = disk(TimeDelta::days(30), 0).await;
    let mut held = request(&f).await;
    tokio::select! {
        () = f.granted() => {}
        answered = &mut held => panic!("answered without holding for a refresh: {answered:?}"),
    }
    // Meanwhile another request on the same credential and model records a 429.
    let select = || crate::testing::select(&f.rt.control, &f.rt.store, "claude", MODEL, &[]);
    let mut refusal = ExecError::local(429, FailureScope::Model, "rate limited");
    refusal.retry_after = Some(Duration::from_secs(600));
    select().expect("a credential").fail(refusal);
    assert!(select().is_none(), "cooling");

    f.mock.gate.add_permits(1);
    let (status, body) = joined(held).await;
    assert_eq!(status, 200, "{body}");
    // A committed attempt reports its outcome after the client has the body.
    tokio::time::timeout(WAIT, async {
        while select().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the later dispatch did not clear the cooldown");
    assert_eq!(seen(&f), [OLD, NEW]);
    assert_eq!(f.grants().len(), 1);
}
