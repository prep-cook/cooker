use super::stream_upstream::{Reply, StreamUpstream};
use super::*;
use ck_provider::antigravity_credits::{Hint, set_hint};
use tokio::io::AsyncWriteExt;

const CONFIG: &str = "oauth:
  providers: {antigravity: {antigravity-credits: true}}
  request-scoped-errors:
    antigravity: [{status: 403, match: [blocked], action: stop}]";
const QUOTA: &str = r#"{"error":{"status":"RESOURCE_EXHAUSTED","message":"quota exhausted"}}"#;

async fn run(upstream: &StreamUpstream, accounts: usize, requests: usize) -> String {
    run_with(upstream, accounts, requests, CONFIG).await
}

async fn run_with(upstream: &StreamUpstream, accounts: usize, requests: usize, config: &str) -> String {
    let (rt, addr, server) = serving(config).await;
    let dir = &rt.config().auth_dir;
    for i in 0..accounts {
        let login = serde_json::json!({"type":"antigravity", "access_token":format!("fake-access-{i}"), "project_id":"p",
            "expired":"2099-01-01T00:00:00Z", "base_url":upstream.url()});
        let path = dir.join(format!("credit-{i}.json"));
        let credential = ck_provider::credentials::from_file(dir, &path, login.to_string().as_bytes())
            .unwrap()
            .unwrap();
        set_hint(
            &credential.id,
            Hint {
                known: true,
                available: true,
            },
        );
        assert!(rt.store.add_runtime(credential));
    }
    let body = BODY.replace("up-model", "claude-sonnet-5-5-high");
    let mut answer = String::new();
    for _ in 0..requests {
        let mut client = admitted_to(&rt, addr, "/v1/chat/completions", &body).await;
        client.write_all(&body.as_bytes()[10..]).await.unwrap();
        answer = response_text(&mut client).await;
    }
    server.abort();
    rt.finish_shutdown().await.unwrap();
    answer
}

fn paid(upstream: &StreamUpstream) -> Vec<bool> {
    upstream
        .captured()
        .iter()
        .map(|request| {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            body.get("enabledCreditTypes").is_some()
        })
        .collect()
}

#[tokio::test]
async fn overload_never_spends_credits() {
    let error = Reply::status(503, "application/json", BOOM);
    let upstream = StreamUpstream::start([error.clone(), error.clone(), error]).await;
    let answer = run(&upstream, 1, 2).await;
    assert_eq!(paid(&upstream), [false]);
    assert!(answer.starts_with("HTTP/1.1 503 "), "{answer}");
}

fn short_limit() -> Reply {
    let body = r#"{"error":{"status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"RATE_LIMIT_EXCEEDED"}]}}"#;
    Reply::status(429, "application/json", body).header("retry-after", "10")
}

#[tokio::test]
async fn short_limit_never_spends_credits() {
    let error = short_limit();
    let upstream = StreamUpstream::start([error.clone(), error]).await;
    let answer = run(&upstream, 1, 2).await;
    assert_eq!(paid(&upstream), [false]);
    assert!(answer.starts_with("HTTP/1.1 429 "), "{answer}");
}

#[tokio::test]
async fn paid_stop_ends_request() {
    let quota = Reply::status(429, "application/json", QUOTA);
    let stop = Reply::status(403, "application/json", r#"{"error":{"message":"blocked"}}"#);
    let upstream = StreamUpstream::start([quota.clone(), quota, stop.clone(), stop]).await;
    let answer = run(&upstream, 2, 1).await;
    assert_eq!(paid(&upstream), [false, false, true]);
    assert!(answer.starts_with("HTTP/1.1 403 "), "{answer}");
}

async fn assert_quota_survives(paid_reply: Reply) {
    let quota = Reply::status(429, "application/json", QUOTA).header("retry-after", "600");
    let stop = Reply::status(403, "application/json", r#"{"error":{"message":"blocked"}}"#);
    let upstream = StreamUpstream::start([quota, paid_reply, stop]).await;
    let answer = run(&upstream, 1, 2).await;
    assert_eq!(paid(&upstream), [false, true, true]);
    assert!(answer.starts_with("HTTP/1.1 403 "), "{answer}");
}

#[tokio::test]
async fn quota_cooldown_allows_credits() {
    let stop = Reply::status(403, "application/json", r#"{"error":{"message":"blocked"}}"#);
    assert_quota_survives(stop).await;
}

#[tokio::test]
async fn quota_survives_paid_503() {
    assert_quota_survives(Reply::status(503, "application/json", BOOM)).await;
}

#[tokio::test]
async fn quota_survives_paid_short_limit() {
    assert_quota_survives(short_limit()).await;
}

#[tokio::test]
async fn challenge_never_spends_credits() {
    let error = Reply::status(403, "text/html", "<title>Just a moment...</title>");
    let upstream = StreamUpstream::start([error.clone(), error]).await;
    run(&upstream, 1, 2).await;
    assert_eq!(paid(&upstream), [false]);
}

fn assert_paid_account(upstream: &StreamUpstream, refused: usize, expected: &[bool]) {
    assert_eq!(paid(upstream), expected);
    let requests = upstream.captured();
    let account = |i: usize| requests[i].header("authorization").unwrap();
    assert_ne!(account(0), account(1));
    for i in 2..requests.len() {
        assert_eq!(account(i), account(refused));
    }
}

#[tokio::test]
async fn overload_then_quota_pays_only_second() {
    let busy = Reply::status(503, "application/json", BOOM);
    let quota = Reply::status(429, "application/json", QUOTA);
    let upstream = StreamUpstream::start([busy.clone(), quota, busy.clone(), busy]).await;
    run(&upstream, 2, 1).await;
    assert_paid_account(&upstream, 1, &[false, false, true]);
}

#[tokio::test]
async fn quota_then_overload_pays_only_first() {
    let busy = Reply::status(503, "application/json", BOOM);
    let quota = Reply::status(429, "application/json", QUOTA);
    let upstream = StreamUpstream::start([quota, busy.clone(), busy.clone(), busy]).await;
    let config = format!("{CONFIG}\nrouting: {{cooldown: {{disable-cooling: true}}}}");
    run_with(&upstream, 2, 1, &config).await;
    assert_paid_account(&upstream, 0, &[false, false, true]);
}

#[tokio::test]
async fn mixed_cooldowns_pay_only_quota() {
    let refused = Reply::status(401, "application/json", BOOM);
    let quota = Reply::status(429, "application/json", QUOTA).header("retry-after", "600");
    let stop = Reply::status(403, "application/json", r#"{"error":{"message":"blocked"}}"#);
    let upstream = StreamUpstream::start([refused, quota, stop.clone(), stop]).await;
    run(&upstream, 2, 2).await;
    assert_paid_account(&upstream, 1, &[false, false, true, true]);
}
