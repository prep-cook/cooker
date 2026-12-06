//! An already-dispatched native Count keeps its business result across capture revocation.
use super::{ADMIN, KEY, Mounted, mount};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

#[allow(dead_code)]
#[path = "../../../../../cooker/tests/slice_chat/http.rs"]
mod http;
#[allow(dead_code)]
#[path = "../../../../../cooker/tests/slice_chat/mock.rs"]
mod mock;
use mock::{Mock, Reply};

const WAIT: Duration = Duration::from_secs(15);
const COUNT: &str = "/v1/messages/count_tokens";
const BODY: &str = r#"{"model":"kimi-k2.8","messages":[{"role":"user","content":"hi"}]}"#;
const ERROR: &str = r#"{"error":{"message":"Counting endpoint unavailable"}}"#;

async fn count_service(mock: &Mock) -> Mounted {
    let doc = json!({"type":"kimi", "access_token":"count-fixture-access", "refresh_token":"count-fixture-refresh",
        "device_id":"count-fixture-device", "base_url":format!("{}/coding",mock.base_url().trim_end_matches("/v1"))});
    mount("kimi-fixture.json", doc, None).await
}

async fn count(proxy: String) -> (String, Value) {
    let response = wreq::Client::new()
        .post(format!("{proxy}{COUNT}"))
        .header("x-api-key", KEY)
        .header("content-type", "application/json")
        .timeout(WAIT)
        .body(BODY)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 404);
    let id = response.headers()["request-id"].to_str().unwrap().to_owned();
    assert!(uuid::Uuid::parse_str(&id).is_ok());
    let body: Value = response.json().await.unwrap();
    assert!(body["request_id"] == id && body["type"] == "error" && body["error"]["type"] == "not_found_error");
    (id, body["error"].clone())
}

async fn set_capture(service: &Mounted, enable: bool) {
    let url = format!("{}/admin/v1/r/setting/observability", service.proxy);
    let client = wreq::Client::new();
    let current = client.get(&url).bearer_auth(ADMIN).timeout(WAIT).send().await.unwrap();
    assert_eq!(current.status().as_u16(), 200);
    let tag = current.headers()["etag"].clone();
    let update = client
        .patch(url)
        .bearer_auth(ADMIN)
        .header("if-match", tag)
        .timeout(WAIT)
        .json(&json!({"logs":{"request-log":enable}}))
        .send()
        .await
        .unwrap();
    assert_eq!(update.status().as_u16(), 200);
    assert_eq!(
        service.rt.config().document["observability"]["logs"]["request-log"].as_bool(),
        Some(enable)
    );
}

async fn revoke_held(service: &Mounted, mock: &Mock) -> (String, Value) {
    let start = Instant::now();
    let pending = tokio::spawn(count(service.proxy.clone()));
    mock.wait_for_requests(1);
    assert!(mock.seen()[0].path == "/coding/v1/messages/count_tokens?beta=true");
    set_capture(service, false).await;
    assert!(service.rt.observation.get().unwrap().snapshot().is_none());
    assert!(
        start.elapsed() < WAIT && !pending.is_finished(),
        "revocation must precede mock deadline"
    );
    mock.release();
    pending.await.unwrap()
}

async fn read(service: &Mounted, id: &str) -> wreq::Response {
    wreq::Client::new()
        .get(format!("{}/v0/management/request-log-by-id/{id}", service.proxy))
        .bearer_auth(ADMIN)
        .timeout(WAIT)
        .send()
        .await
        .unwrap()
}

async fn check_records(service: &Mounted, old: &str, fresh: &str) {
    let deadline = Instant::now() + Duration::from_secs(3);
    let fresh = loop {
        let response = read(service, fresh).await;
        if response.status().as_u16() != 404 || Instant::now() >= deadline {
            break response;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    };
    assert_eq!(fresh.status().as_u16(), 200);
    let rows: Vec<Value> = fresh
        .text()
        .await
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(rows.len() == 4 && rows[0]["route"] == COUNT && rows[0]["schema"] == "obs1.v2");
    assert!(rows[2]["kind"] == "count_neutral" && rows[3]["terminal"] == "eof");
    assert_eq!(read(service, old).await.status().as_u16(), 404);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires isolated private /data, loopback, and the pinned Cooker binary"]
async fn held_count_revoked_epoch_preserves_business_rejection() {
    let mock = Mock::start(vec![Reply::HeldJson(404, ERROR.into()), Reply::Json(404, ERROR.into())]);
    let service = count_service(&mock).await;
    let quota = service.rt.control.quota();
    let revision = quota.revisions();
    let file = service.quota_dir.join("quota.json");
    let before = std::fs::read(&file).unwrap();
    let (old, error) = revoke_held(&service, &mock).await;
    set_capture(&service, true).await;
    let owner = service.rt.observation.get().unwrap();
    let epoch = owner.snapshot().expect("reenabled capture epoch");
    assert!(epoch != service.epoch);
    let (fresh, control_error) = count(service.proxy.clone()).await;
    assert!(old != fresh && error == control_error);
    let seen = mock.seen();
    assert!(seen.len() == 2 && seen[0].path == seen[1].path && seen[0].body == seen[1].body);
    check_records(&service, &old, &fresh).await;
    assert!(owner.snapshot() == Some(epoch));
    assert!(quota.revisions() == revision && quota.balance("realtime-issuer") == Some(100));
    assert!(before == std::fs::read(file).unwrap());
    eprintln!("WITNESS sent=1+1 epoch=ready/off/new-ready wire=404/404 records=404/200 quota=unchanged");
    service.stop.send(()).unwrap();
    service.serving.await.unwrap().unwrap();
    service.writer.shutdown().await.unwrap();
}
