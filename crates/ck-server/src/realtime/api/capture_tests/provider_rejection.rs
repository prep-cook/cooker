use super::*;
use crate::observability::capture::projection::Record;
use mounted::{ADMIN, KEY};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};

const CALL: &str = "/v1/realtime/calls";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires isolated private /data, loopback, and the pinned Cooker binary"]
async fn mounted_provider_rejection_structural_readback() {
    let sends = Arc::new(AtomicUsize::new(0));
    let count = sends.clone();
    let upstream = serve(axum::Router::new().route(
        "/calls",
        axum::routing::post(move || async move {
            count.fetch_add(1, Ordering::SeqCst);
            (StatusCode::UNPROCESSABLE_ENTITY, "synthetic rejection")
        }),
    ))
    .await;
    let mut service = mounted::start(upstream).await;
    let quota = service.rt.control.quota();
    let revision = quota.revisions();
    let file = service.quota_dir.join("quota.json");
    let image = std::fs::read(&file).unwrap();
    let client = wreq::Client::new();
    let call = client
        .post(format!("{}{CALL}", service.proxy))
        .bearer_auth(KEY)
        .header("content-type", "application/json")
        .body(r#"{"sdp":"v=0","session":{"model":"gpt-live-1-codex"}}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(call.status().as_u16(), 422);
    assert!(call.bytes().await.unwrap().as_ref() == b"synthetic rejection");
    assert_eq!(sends.load(Ordering::SeqCst), 1);
    assert_eq!(quota.balance("realtime-issuer"), Some(100));
    assert_eq!(quota.revisions(), revision);
    assert!(std::fs::read(&file).unwrap() == image);
    eprintln!(
        "WITNESS POST {CALL} status=422 body=delivered provider_calls=1 balance=100 quota_image_and_revisions=unchanged"
    );
    let id = service.ids.try_recv().unwrap();
    let url = format!("{}/admin/v0/logs/requests/{id}", service.proxy);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let response = loop {
        let response = client.get(&url).bearer_auth(ADMIN).send().await.unwrap();
        if response.status().as_u16() != 404 || tokio::time::Instant::now() >= deadline {
            break response;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(
        response.status().as_u16(),
        200,
        "authorized provider rejection readback; retention_unavailable={}",
        response
            .json::<Value>()
            .await
            .ok()
            .is_some_and(|body| body["errors"][0]["detail"] == "request observation retention unavailable")
    );
    assert!(service.rt.observation.get().unwrap().snapshot() == Some(service.epoch));
    assert!(response.headers().get("content-type").unwrap() == "application/x-ndjson");
    check_rejection(&response.text().await.unwrap(), revision);
    service.stop.send(()).unwrap();
    service.serving.await.unwrap().unwrap();
    service.writer.shutdown().await.unwrap();
}

fn check_rejection(text: &str, revision: ck_quota::Revisions) {
    let rows: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(rows[0]["route"], CALL);
    assert_eq!(rows[0]["method"], "POST");
    let kinds = [
        "head",
        "call_offer",
        "gateway_attempt",
        "attempt_result",
        "head",
        "delivery",
    ];
    assert_eq!(rows.len(), kinds.len() + 1);
    for (i, (mut row, kind)) in rows[1..].iter().cloned().zip(kinds).enumerate() {
        assert_eq!(row["kind"], kind);
        assert_eq!(row.as_object_mut().unwrap().remove("seq"), Some(Value::from(i + 1)));
        let typed: Record = serde_json::from_value(row.clone()).unwrap();
        assert!(serde_json::to_value(typed).unwrap() == row, "extra fields in export");
    }
    assert_eq!(rows[3]["attempt"], 1);
    assert_eq!(rows[3]["physical_sends"], "unknown");
    let result = &rows[4];
    assert_eq!(result["attempt"], 1);
    assert_eq!(result["view"], "upstream_response");
    assert_eq!(result["outcome"], "failed");
    assert_eq!(
        result["failure"],
        json!({"origin":"provider","terminal":"rejected","phase":"before_output","status":422})
    );
    assert!(result["reported_total"].is_null() && result["charged"].is_null());
    assert_eq!(result["live_revision"], revision.live);
    assert_eq!(result["saved_revision"], revision.saved);
    assert_eq!(rows[5]["status"], 422);
    assert_eq!(rows[6]["view"], "client_response");
    assert_eq!(rows[6]["terminal"], "eof");
}
