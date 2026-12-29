//! A request on an OAuth credential the upstream refuses, or that is not ready to be sent
//! with, over loopback upstreams of three providers.

use std::sync::Arc;
use std::time::Duration;

use chrono::TimeDelta;
use ck_config::Config;
use ck_data_control::{DataControl, RequestIds};
use serde_json::{Value, json};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest as _};

use super::par_refresh_harness::*;
use crate::Runtime;

/// One provider's credential, its inference request and the tokens its upstream sees.
struct Provider {
    id: &'static str,
    path: &'static str,
    body: &'static str,
    old: &'static str,
    new: &'static str,
    spare: &'static str,
    file: fn(&str) -> Value,
}

const CLAUDE: Provider = Provider {
    id: "claude.json",
    path: "/v1/messages",
    body: r#"{"model":"claude-sonnet-4-5-20250929","max_tokens":8,"messages":[{"role":"user","content":"hi"}]}"#,
    old: "sk-ant-oat-old-fake",
    new: "sk-ant-oat-new-fake",
    spare: "sk-ant-oat-spare-fake",
    file: |access| claude_file(access, "claude-ref-A", TimeDelta::days(30)),
};

const CODEX: Provider = Provider {
    id: "codex.json",
    path: "/v1/chat/completions",
    body: r#"{"model":"gpt-5.5","messages":[{"role":"user","content":"hi"}]}"#,
    old: "outer-old",
    new: "outer-access-refreshed",
    spare: "outer-spare",
    file: |access| token_file("codex", access, "codex-ref-A"),
};

const KIMI: Provider = Provider {
    id: "kimi.json",
    path: "/v1/chat/completions",
    body: r#"{"model":"kimi-k2","messages":[{"role":"user","content":"hi"}]}"#,
    old: "kimi-old",
    new: "kimi-refreshed",
    spare: "kimi-spare",
    file: |access| token_file("kimi", access, "kimi-ref-A"),
};

const PROVIDERS: [Provider; 3] = [CLAUDE, CODEX, KIMI];

fn token_file(provider: &str, access: &str, refresh: &str) -> Value {
    json!({
        "type": provider,
        "access_token": access,
        "refresh_token": refresh,
        "expired": (chrono::Utc::now() + TimeDelta::days(30)).to_rfc3339(),
    })
}

impl Provider {
    /// The credential, preferred, and with `spare` another one that needs no refresh.
    async fn disk(&self, spare: bool, permits: usize) -> Disk {
        let mut first = (self.file)(self.old);
        first["priority"] = json!(10);
        self.disk_of(first, spare, permits).await
    }

    async fn disk_of(&self, first: Value, spare: bool, permits: usize) -> Disk {
        let other = (self.file)(self.spare);
        let mut files = vec![(self.id, &first)];
        if spare {
            files.push(("spare.json", &other));
        }
        let mut f = Disk::gated(&files, permits).await;
        // The default strategy picks among equals at random.
        let mut config =
            Config::parse("access:\n  api-keys: [client-key]\nrouting: {strategy: round-robin}\n").unwrap();
        config.auth_dir = f.backend.auth_dir();
        rebuild(&mut f, crate::testing::control_blocking(config));
        f
    }

    fn bearers(&self, tokens: &[&str]) -> Vec<String> {
        tokens.iter().map(|token| format!("Bearer {token}")).collect()
    }

    async fn send(&self, rt: &Arc<Runtime>) -> JoinHandle<(u16, String)> {
        let url = format!("http://{}{}", serve(rt).await, self.path);
        let body = self.body;
        tokio::spawn(async move {
            let response = wreq::Client::builder()
                .no_proxy()
                .build()
                .unwrap()
                .post(url)
                .header("authorization", "Bearer client-key")
                .header("content-type", "application/json")
                .body(body)
                .send()
                .await
                .unwrap();
            (response.status().as_u16(), response.text().await.unwrap())
        })
    }
}

/// A runtime over the stored credentials, with the loopback upstream as their endpoint.
fn rebuild(f: &mut Disk, control: Arc<DataControl>) {
    let mut scanned = f.backend.scan(&control.config()).unwrap();
    for credential in &mut scanned.credentials {
        let base = match credential.provider.as_str() {
            "kimi" => format!("{}/coding", f.mock.base),
            _ => f.mock.base.clone(),
        };
        credential.attributes.insert("base_url".into(), base);
    }
    let streams = ck_stream::Store::open(ck_stream::Config::from_environment().unwrap()).unwrap();
    f.rt = Runtime::new(control, streams, scanned.credentials, f.backend.clone()).unwrap();
    point_executors(&mut f.rt, &f.mock.base);
    f.rt.store.note_loaded(&scanned.read);
}

async fn serve(rt: &Arc<Runtime>) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = crate::router(rt.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    address
}

fn seen(f: &Disk) -> Vec<String> {
    f.mock.seen.lock().unwrap().clone()
}

async fn until(what: &str, done: impl Fn() -> bool) {
    tokio::time::timeout(WAIT, async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capped_refresh_does_not_hold_a_codex_request_or_repeat_on_reload() {
    let now = chrono::Utc::now();
    let mut doc = (CODEX.file)(CODEX.new);
    doc["expired"] = json!((now + TimeDelta::hours(36)).to_rfc3339());
    doc["last_refresh"] = json!((now - TimeDelta::hours(12)).to_rfc3339());
    let f = CODEX.disk_of(doc, false, 0).await;
    let (status, _) = joined(CODEX.send(&f.rt).await).await;
    assert_eq!(status, 200);
    assert_eq!(seen(&f), CODEX.bearers(&[CODEX.new]));
    assert!(f.grants().is_empty());

    f.mock.gate.add_permits(1);
    prepare(&f.other_process(), CODEX.id).await.unwrap();
    assert!(f.grants().is_empty(), "reloading the stored token triggered a grant");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_401_refreshes_once_and_the_retry_answers() {
    for provider in PROVIDERS {
        let f = provider.disk(false, 1000).await;
        let (status, body) = joined(provider.send(&f.rt).await).await;
        assert_eq!(status, 200, "{}: {body}", provider.id);
        assert_eq!(seen(&f), provider.bearers(&[provider.old, provider.new]));
        assert_eq!(f.grants().len(), 1, "{}", provider.id);
        assert_eq!(f.current(provider.id).str("access_token"), Some(provider.new));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_401_fails_over_without_another_refresh() {
    for provider in PROVIDERS {
        let f = provider.disk(true, 1000).await;
        f.mock.revoked.store(true, std::sync::atomic::Ordering::SeqCst);
        let (status, body) = joined(provider.send(&f.rt).await).await;
        assert_eq!(status, 200, "{}: {body}", provider.id);
        assert_eq!(
            seen(&f),
            provider.bearers(&[provider.old, provider.new, provider.spare])
        );
        assert_eq!(f.grants().len(), 1, "{}", provider.id);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_refresh_token_stops_use_of_the_credential() {
    for provider in [CLAUDE, KIMI] {
        let f = provider.disk(true, 1000).await;
        f.mock.refuse.store(true, std::sync::atomic::Ordering::SeqCst);
        for _ in 0..2 {
            let (status, body) = joined(provider.send(&f.rt).await).await;
            assert_eq!(status, 200, "{body}");
        }
        assert!(f.rt.store.tokens_rejected(&f.current(provider.id)));
        assert_eq!(
            seen(&f),
            provider.bearers(&[provider.old, provider.spare, provider.spare])
        );
        assert_eq!(f.grants().len(), 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_due_kimi_refresh_needs_a_terminal_reason_to_block_the_account() {
    for (answer, rejected) in [
        (INVALID_GRANT, false),
        (
            r#"{"error":"invalid_grant","error_description":"Refresh token revoked"}"#,
            true,
        ),
    ] {
        let mut document = (KIMI.file)(KIMI.old);
        document["expired"] = (chrono::Utc::now() - TimeDelta::minutes(1)).to_rfc3339().into();
        let f = KIMI.disk_of(document, false, 10).await;
        f.mock.refuse.store(true, std::sync::atomic::Ordering::SeqCst);
        *f.mock.refusal.lock().unwrap() = answer;
        assert!(prepare(&f.rt, KIMI.id).await.is_err());
        assert_eq!(f.grants().len(), 1);
        assert_eq!(f.rt.store.tokens_rejected(&f.current(KIMI.id)), rejected);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_401s_share_one_refresh() {
    for provider in PROVIDERS {
        let f = provider.disk(false, 0).await;
        let requests = [provider.send(&f.rt).await, provider.send(&f.rt).await];
        until("both refusals", || seen(&f).len() == 2).await;
        f.granted().await;
        f.mock.gate.add_permits(10);
        for request in requests {
            let (status, body) = joined(request).await;
            assert_eq!(status, 200, "{}: {body}", provider.id);
        }
        let tokens = [provider.old, provider.old, provider.new, provider.new];
        assert_eq!(seen(&f), provider.bearers(&tokens));
        assert_eq!(f.grants().len(), 1, "{}", provider.id);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_leaves_during_the_refresh_loses_no_token_and_is_not_retried() {
    for provider in PROVIDERS {
        let f = provider.disk(false, 0).await;
        let request = provider.send(&f.rt).await;
        f.granted().await;
        request.abort();
        until("the request to end", || f.rt.control.request_ids().live() == 0).await;
        f.mock.gate.add_permits(1);
        until("the rotated tokens", || {
            f.current(provider.id).str("access_token") == Some(provider.new)
        })
        .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(seen(&f), provider.bearers(&[provider.old]));
    }
}

/// The turn of a WebSocket client that left is read to its end: its 401 is the credential's
/// result, and nothing is sent for it again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_401_after_the_socket_client_left_is_recorded_and_not_retried() {
    let f = CODEX.disk(false, 1000).await;
    f.mock.answers.forget_permits(1000);
    let address = serve(&f.rt).await;
    let mut request = format!("ws://{address}/v1/responses").into_client_request().unwrap();
    request
        .headers_mut()
        .insert("authorization", "Bearer client-key".parse().unwrap());
    let stream = tokio::net::TcpStream::connect(address).await.unwrap();
    let (mut client, _) = tokio_tungstenite::client_async(request, stream).await.unwrap();
    let create = r#"{"type":"response.create","model":"gpt-5.5","input":"hi","store":false}"#;
    futures_util::SinkExt::send(&mut client, tungstenite::Message::text(create))
        .await
        .unwrap();
    until("the upstream request", || seen(&f).len() == 1).await;
    drop(client);
    tokio::time::sleep(Duration::from_millis(200)).await;
    f.mock.answers.add_permits(1000);
    until("the turn to end", || f.rt.control.request_ids().live() == 0).await;
    until("the failure", || f.rt.store.stats().failure == 1).await;
    assert_eq!(seen(&f), CODEX.bearers(&[CODEX.old]));
    assert!(f.grants().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_answered_attempt_is_charged() {
    for provider in PROVIDERS {
        let mut f = provider.disk(false, 1000).await;
        let mut config =
            Config::parse("access: {api-keys: [{key: client-key, limit: {tokens: 100, reset: never}}]}\n").unwrap();
        config.auth_dir = f.backend.auth_dir();
        let counts = Arc::new(crate::testing::Counts::default());
        let (quota, _writer) = ck_quota::start(counts, Arc::new(ck_quota::TokioClock)).await.unwrap();
        let control = DataControl::new(Arc::new(config), quota.clone(), RequestIds::new(16));
        rebuild(&mut f, Arc::new(control));
        let (status, body) = joined(provider.send(&f.rt).await).await;
        assert_eq!(status, 200, "{}: {body}", provider.id);
        assert_eq!(seen(&f), provider.bearers(&[provider.old, provider.new]));
        assert_eq!(quota.standing("key-1").unwrap().used, 2, "{}", provider.id);
    }
}

/// A Claude OAuth document as uploaded, without the identity its requests carry.
fn anonymous() -> Value {
    let mut file = (CLAUDE.file)(CLAUDE.new);
    let fields = file.as_object_mut().unwrap();
    fields.remove("account_uuid");
    fields.remove("claude_device_ids");
    file["priority"] = json!(10);
    file
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_credential_without_identity_gets_one_before_the_first_send() {
    let f = CLAUDE.disk_of(anonymous(), false, 1000).await;
    let (status, body) = joined(CLAUDE.send(&f.rt).await).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(f.current(CLAUDE.id).str("account_uuid"), Some("acct-fake"));
    assert_eq!(seen(&f), CLAUDE.bearers(&[CLAUDE.new]));
    assert!(f.grants().is_empty());
}

/// Preparing the picked credential does not hand the request to the next one in rotation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_prepared_credential_keeps_its_request() {
    let mut file = anonymous();
    file.as_object_mut().unwrap().remove("priority");
    let f = CLAUDE.disk_of(file, true, 1000).await;
    let (status, body) = joined(CLAUDE.send(&f.rt).await).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(seen(&f), CLAUDE.bearers(&[CLAUDE.new]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_credential_that_cannot_be_prepared_fails_over_unsent() {
    let mut f = CLAUDE.disk_of(anonymous(), true, 1000).await;
    let oauth = ck_provider::oauth::OAuth::with_endpoints(
        wreq::Client::builder().no_proxy().build().unwrap(),
        &format!("{}/claude/token", f.mock.base),
        &format!("{}/missing", f.mock.base),
        &format!("{}/missing", f.mock.base),
    );
    let claude = ck_provider::claude::ClaudeExecutor::new(&f.mock.base).unwrap();
    Arc::get_mut(&mut f.rt).unwrap().executors.claude = claude.with_oauth(oauth);
    let (status, body) = joined(CLAUDE.send(&f.rt).await).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(seen(&f), CLAUDE.bearers(&[CLAUDE.spare]));
    until("both results", || {
        let stats = f.rt.store.stats();
        (stats.success, stats.failure) == (1, 1)
    })
    .await;
}
