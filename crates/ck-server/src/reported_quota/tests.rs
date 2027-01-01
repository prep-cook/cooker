use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::post;
use futures_util::FutureExt as _;
use serde_json::json;
use tokio::sync::{mpsc, oneshot};
use tower::ServiceExt as _;

use super::*;

fn account(rt: &Runtime, id: &str, token: &str, base_url: &str) -> Credential {
    let dir = &rt.config().auth_dir;
    let data = json!({"type":"kimi","access_token":token,"device_id":"fixture-device","base_url":base_url});
    ck_provider::credentials::from_document(dir, &dir.join(id), data.as_object().unwrap().clone())
        .unwrap()
        .unwrap()
}

type ResultOfRead = Result<ck_provider::reported_quota::Reading, Failure>;

fn hold_reads(rt: &Runtime) -> mpsc::UnboundedReceiver<(String, oneshot::Sender<ResultOfRead>)> {
    let (send, pending) = mpsc::unbounded_channel();
    assert!(
        rt.quota_reader
            .set(Box::new(move |provider, token, proxy| {
                assert_eq!(provider, Reader::Kimi);
                assert_eq!(proxy, Proxy::Direct);
                let (give, held) = oneshot::channel();
                send.send((token, give)).unwrap();
                async move { held.await.unwrap_or(Err(Failure::ProbeFailed)) }.boxed()
            }))
            .is_ok()
    );
    pending
}

fn report(plan: &str) -> ResultOfRead {
    Ok(ck_provider::reported_quota::Reading {
        plan: Some(plan.into()),
        ..Default::default()
    })
}

#[tokio::test(start_paused = true)]
async fn repeated_replies_coalesce_and_failures_keep_the_last_report() {
    let rt = crate::testing::runtime("{}").await;
    rt.store.reconcile(vec![
        account(&rt, "active.json", "test-active", ""),
        account(&rt, "idle.json", "test-idle", ""),
    ]);
    let active = rt.store.get("active.json").unwrap();
    let idle = rt.store.get("idle.json").unwrap();
    let mut reads = hold_reads(&rt);
    assert!(reads.try_recv().is_err());
    assert!(rt.store.quota_reports.0.lock().unwrap().is_empty());
    for _ in 0..100 {
        rt.observe_quota(&active);
    }
    let (token, deliver) = reads.recv().await.unwrap();
    assert_eq!(token, "test-active");
    tokio::time::advance(INTERVAL + Duration::from_secs(1)).await;
    rt.observe_quota(&active);
    assert!(reads.try_recv().is_err());
    assert!(deliver.send(report("Standard")).is_ok());
    rt.tasks.close();
    rt.tasks.wait().await;
    assert_eq!(
        rt.credential_quota(&active).unwrap().subscription.unwrap().plan,
        "Standard"
    );
    rt.observe_quota(&active);
    let (_, deliver) = reads.recv().await.unwrap();
    assert!(deliver.send(Err(Failure::TokenRefused)).is_ok());
    rt.tasks.wait().await;
    tokio::time::advance(INTERVAL - Duration::from_secs(1)).await;
    rt.observe_quota(&active);
    tokio::task::yield_now().await;
    assert!(reads.try_recv().is_err());
    assert_eq!(
        rt.credential_quota(&active).unwrap().subscription.unwrap().plan,
        "Standard"
    );
    assert!(rt.credential_quota(&idle).is_none());
    let set_auto_quota = |enabled| {
        let mut cfg = Config::parse(&format!("oauth: {{auto-quota: {enabled}}}")).unwrap();
        cfg.auth_dir = rt.config().auth_dir.clone();
        assert!(rt.publish_config(cfg));
    };
    tokio::time::advance(Duration::from_secs(1)).await;
    let workers = rt.quota_workers.try_acquire_many(MAX_READINGS as u32).unwrap();
    rt.observe_quota(&active);
    set_auto_quota(false);
    drop(workers);
    rt.observe_quota(&idle);
    tokio::time::timeout(Duration::from_secs(1), rt.tasks.wait())
        .await
        .unwrap();
    assert!(reads.try_recv().is_err());
    assert!(!rt.store.quota_reports.0.lock().unwrap().contains_key(&idle.id));
    assert_eq!(
        rt.credential_quota(&active).unwrap().subscription.unwrap().plan,
        "Standard"
    );

    let (fetched, ()) = tokio::join!(rt.fetch_quota(&active), async {
        let (token, deliver) = reads.recv().await.unwrap();
        assert_eq!(token, "test-active");
        assert!(deliver.send(report("Manual")).is_ok());
    });
    assert_eq!(fetched.unwrap().subscription.unwrap().plan, "Manual");
    tokio::time::advance(INTERVAL).await;
    set_auto_quota(true);
    assert!(reads.try_recv().is_err());
    rt.observe_quota(&active);
    let (token, deliver) = reads.recv().await.unwrap();
    assert_eq!(token, "test-active");
    assert!(deliver.send(report("Next")).is_ok());
    rt.tasks.wait().await;
    assert_eq!(rt.credential_quota(&active).unwrap().subscription.unwrap().plan, "Next");
    assert_eq!(rt.store.stats(), Default::default());
    assert_eq!(rt.store.activity(&active.id), Default::default());
}

#[tokio::test(start_paused = true)]
async fn quota_workers_cap_concurrency_and_drop_reports_on_login_replacement() {
    let rt = crate::testing::runtime("{}").await;
    let credentials: Vec<_> = (0..5)
        .map(|index| account(&rt, &format!("{index}.json"), &format!("test-{index}"), ""))
        .collect();
    rt.store.reconcile(credentials);
    let mut reads = hold_reads(&rt);
    for c in rt.store.snapshot() {
        rt.observe_quota(&c);
    }
    let mut live = HashMap::new();
    for _ in 0..4 {
        let (token, deliver) = reads.recv().await.unwrap();
        live.insert(token, deliver);
    }
    tokio::task::yield_now().await;
    assert!(reads.try_recv().is_err());
    let replaced = live.keys().next().unwrap().clone();
    let id = format!("{}.json", replaced.strip_prefix("test-").unwrap());
    let old = rt.store.get(&id).unwrap();
    rt.store.reconcile(vec![account(&rt, &id, "new-login", "")]);
    let replacement = rt.store.get(&id).unwrap();
    assert!(live.remove(&replaced).unwrap().send(report("Discarded")).is_ok());
    rt.observe_quota(&replacement);
    let (token, deliver) = reads.recv().await.unwrap();
    assert_eq!(token, "new-login");
    assert!(deliver.send(report("Current")).is_ok());
    drop(live);
    rt.tasks.close();
    rt.tasks.wait().await;
    assert!(rt.credential_quota(&old).is_none());
    assert_eq!(
        rt.credential_quota(&replacement).unwrap().subscription.unwrap().plan,
        "Current"
    );
    rt.store.reconcile(Vec::new());
    assert!(rt.store.quota_reports.0.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_slow_quota_read_does_not_hold_a_clients_429() {
    let rt = crate::testing::runtime("{}").await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let upstream = Router::new().route(
        "/v1/responses",
        post(|| async { (StatusCode::TOO_MANY_REQUESTS, "{}") }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    rt.store
        .reconcile(vec![account(&rt, "active.json", "test-active", &base)]);
    let mut reads = hold_reads(&rt);
    let request = Request::post("/v1/responses")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"model":"kimi-k3","input":"hi"}"#))
        .unwrap();
    let answer = crate::app(rt.clone(), Router::new()).oneshot(request);
    let (answer, waiting) = tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(answer, reads.recv()) })
        .await
        .unwrap();
    let answer = answer.unwrap();
    assert_eq!(answer.status(), StatusCode::TOO_MANY_REQUESTS);
    let (token, deliver) = waiting.unwrap();
    assert_eq!(token, "test-active");
    assert!(axum::body::to_bytes(answer.into_body(), 65536).await.is_ok());
    let before = rt.store.stats();
    assert_eq!(before.failure, 1);
    assert!(deliver.send(report("Standard")).is_ok());
    rt.tasks.close();
    rt.tasks.wait().await;
    assert_eq!(rt.store.stats(), before);
    assert_eq!(rt.store.activity("active.json").failed, 1);
    server.abort();
}

#[tokio::test]
async fn quota_renews_the_sign_in_without_clearing_its_unauthorized_cooldown() {
    use ck_quota::upstream::{LastError, Record};
    use std::time::{Instant as Now, SystemTime};

    let rt = crate::testing::runtime("{}\n").await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/refresh", listener.local_addr().unwrap());
    let upstream = Router::new().route(
        "/refresh",
        post(|body: String| async move {
            assert!(body.contains("refresh_token=fixture-quota-refresh"));
            axum::Json(
                json!({"access_token":"renewed-test-token","refresh_token":"next-test-refresh","expires_in":3600}),
            )
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let db = rt.store.credential_backend();
    let path = db.auth_dir().join("account.json");
    let data = json!({"type":"xai","access_token":"old-test-token","refresh_token":"fixture-quota-refresh",
        "expired":"2001-01-01T00:00:00Z","token_endpoint":endpoint,"proxy_url":"direct"});
    let bytes = data.to_string();
    db.save(&path, bytes.as_bytes()).unwrap();
    rt.store.reconcile(vec![
        ck_provider::credentials::from_file(&db.auth_dir(), &path, bytes.as_bytes())
            .unwrap()
            .unwrap(),
    ]);
    let c = rt.store.get("account.json").unwrap();
    let up = rt.control.selector().upstream();
    let wall = SystemTime::now();
    let record = Record {
        auth_id: c.id.clone(),
        next_retry_after: Some(wall + Duration::from_secs(60)),
        last_error: Some(LastError {
            http_status: 401,
            ..Default::default()
        }),
        ..Default::default()
    };
    assert!(up.restore(&c.id, &record, Now::now(), wall));
    assert!(
        rt.quota_reader
            .set(Box::new(|reader, token, _| {
                assert_eq!(reader, Reader::Xai);
                assert_eq!(token, "renewed-test-token");
                async { report("Standard") }.boxed()
            }))
            .is_ok()
    );
    assert!(rt.fetch_quota(&c).await.is_ok());
    let current = rt.store.get(&c.id).unwrap();
    assert_eq!(current.str("refresh_token"), Some("next-test-refresh"));
    assert!(up.cooling(&c.id, "", Now::now()));
    assert_eq!(
        rt.credential_quota(&current).unwrap().subscription.unwrap().plan,
        "Standard"
    );
    assert_eq!(rt.store.stats(), Default::default());
    server.abort();
}
