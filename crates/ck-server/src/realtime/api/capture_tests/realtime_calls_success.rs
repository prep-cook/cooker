use super::*;
use crate::observability::capture::projection::Record;
use mounted::{ADMIN, KEY};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};

const CALL: &str = "/v1/realtime/calls";
const LOCATION: &str = "/v1/realtime/calls/call-123";
const HANGUP: &str = "/v1/realtime/calls/call-123/hangup";
const HANGUP_ROUTE: &str = "/v1/realtime/calls/{call_id}/hangup";
const MODEL: &str = "gpt-live-1-codex";
const ANSWER: &str = "v=0\r\no=upstream-answer\r\n";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires isolated private /data, loopback, and the pinned Cooker binary"]
async fn mounted_realtime_calls_success_structural_readback() {
    let calls = Arc::new(AtomicUsize::new(0));
    let hangups = Arc::new(AtomicUsize::new(0));
    let upstream = counted_upstream(calls.clone(), hangups.clone()).await;
    let mut service = mounted::start(upstream).await;
    let quota = service.rt.control.quota();
    assert_eq!(quota.balance("realtime-issuer"), Some(100));
    let revision = quota.revisions();
    let quota_file = service.quota_dir.join("quota.json");
    let quota_image = std::fs::read(&quota_file).unwrap();
    let client = wreq::Client::new();
    let call = client
        .post(format!("{}{CALL}", service.proxy))
        .bearer_auth(KEY)
        .header(header::CONTENT_TYPE, "application/json")
        .body(json!({"sdp": "v=0", "session": {"model": MODEL}}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(call.status().as_u16(), 201, "realtime calls answer");
    assert!(call.headers().get(header::LOCATION).is_some_and(|h| h == LOCATION));
    assert!(call.bytes().await.unwrap().as_ref() == ANSWER.as_bytes());
    assert_eq!(hangups.load(Ordering::SeqCst), 0);

    let hangup = client
        .post(format!("{}{HANGUP}", service.proxy))
        .bearer_auth(KEY)
        .header(header::CONTENT_TYPE, "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(hangup.status().as_u16(), 200, "pinned owned hangup");
    assert!(hangup.bytes().await.unwrap().as_ref() == br#"{"ok":true}"#);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(hangups.load(Ordering::SeqCst), 1);
    eprintln!("WITNESS delivered POST {CALL}=201 pinned_hangup=200 mock_call_hits=1 mock_hangup_hits=1");

    let ids = [service.ids.try_recv().unwrap(), service.ids.try_recv().unwrap()];
    assert!(ids[0] != ids[1] && ids.iter().all(|id| uuid::Uuid::parse_str(id).is_ok()));
    assert!(matches!(
        service.ids.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    let call = guarded_export(&client, &service.proxy, &ids[0], CALL).await;
    let hangup = guarded_export(&client, &service.proxy, &ids[1], HANGUP_ROUTE).await;
    assert!(check_export(&call, CALL, revision) != check_export(&hangup, HANGUP_ROUTE, revision));
    match service.rt.observation.get().unwrap().snapshot() {
        Some(epoch) => assert!(epoch == service.epoch, "capture epoch changed after readback"),
        None => panic!("capture epoch unavailable after both guarded exports"),
    }
    assert_eq!(quota.balance("realtime-issuer"), Some(100));
    assert!(quota.revisions() == revision, "live or saved quota revision changed");
    assert!(
        std::fs::read(&quota_file).unwrap() == quota_image,
        "quota image changed"
    );
    service.stop.send(()).unwrap();
    service.serving.await.unwrap().unwrap();
    service.writer.shutdown().await.unwrap();
    eprintln!(
        "WITNESS guarded_exports=200,200 distinct_typed_records=true logical_attempts=1,1 http_eof=1,1 epoch=stable quota_unchanged=true"
    );
}

async fn counted_upstream(call_hits: Arc<AtomicUsize>, hangup_hits: Arc<AtomicUsize>) -> String {
    serve(
        axum::Router::new()
            .route(
                "/calls",
                axum::routing::post(move || async move {
                    call_hits.fetch_add(1, Ordering::SeqCst);
                    (
                        StatusCode::CREATED,
                        [
                            (header::CONTENT_TYPE, "application/sdp"),
                            (header::LOCATION, "/v1/live/call-123"),
                        ],
                        ANSWER,
                    )
                }),
            )
            .route(
                HANGUP,
                axum::routing::post(move || async move {
                    hangup_hits.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!({"ok": true}))
                }),
            ),
    )
    .await
}

async fn guarded_export(client: &wreq::Client, proxy: &str, id: &str, route: &str) -> String {
    let url = format!("{proxy}/v0/management/request-log-by-id/{id}");
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let response = client.get(&url).bearer_auth(ADMIN).send().await.unwrap();
            if response.status().as_u16() == 404 {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
            assert_eq!(response.status().as_u16(), 200, "guarded export for {route}");
            assert!(
                response
                    .headers()
                    .get(header::CONTENT_TYPE)
                    .is_some_and(|h| h == "application/x-ndjson")
            );
            return response.text().await.unwrap();
        }
    })
    .await
    .unwrap_or_else(|_| panic!("guarded export for {route} not available within three seconds"))
}

fn check_export(text: &str, route: &str, revision: ck_quota::Revisions) -> uuid::Uuid {
    assert!(
        [
            MODEL,
            "v=0",
            "upstream-answer",
            "call-123",
            "session",
            "{\\\"ok\\\":true}"
        ]
        .iter()
        .all(|needle| !text.contains(needle)),
        "wire material in structural export for {route}"
    );
    let mut rows = text.lines().map(|line| {
        serde_json::from_str::<Value>(line)
            .ok()
            .expect("invalid structured line")
    });
    let envelope = rows.next().unwrap();
    let id = envelope["capture_id"].as_str().expect("no capture ID");
    assert!(
        id.len() == 32 && envelope == json!({"capture_id": id, "schema": "obs1.v1", "method": "POST", "route": route})
    );
    let (request_kind, response_kind, status) = if route == CALL {
        ("call_offer", "call_answer", 201)
    } else {
        ("pinned_hangup", "hangup_accepted", 200)
    };
    let facts = [
        ("client_request", "head"),
        ("client_request", request_kind),
        ("upstream_request", "gateway_attempt"),
        ("upstream_response", "attempt_result"),
        ("client_response", "head"),
        ("client_response", response_kind),
        ("client_response", "delivery"),
    ];
    for (i, (view, kind)) in facts.into_iter().enumerate() {
        let mut row = rows.next().expect("missing typed fact");
        assert!(
            row["view"] == view && row["kind"] == kind,
            "expected {kind} for {route}"
        );
        assert!(row.as_object_mut().unwrap().remove("seq") == Some(Value::from(i + 1)));
        let typed: Record = serde_json::from_value(row.clone()).ok().expect("not a typed fact");
        assert!(
            serde_json::to_value(typed).unwrap() == row,
            "extra fields for {route} {kind}"
        );
        match (view, kind) {
            (_, "gateway_attempt") => {
                assert!(row["attempt"] == 1 && row["physical_sends"] == "unknown");
                if route == CALL {
                    let ordinal = row["selected_model"]["ordinal"].as_u64().unwrap();
                    let wire = &row["outbound_model"];
                    assert!(
                        ordinal > 0 && (wire.as_u64() == Some(ordinal) || wire["ordinal"].as_u64() == Some(ordinal))
                    );
                } else {
                    assert!(
                        row["selected_model"] == json!({"category": "unavailable"})
                            && row["outbound_model"] == "unavailable"
                    );
                }
            }
            (_, "attempt_result") => {
                assert!(row["attempt"] == 1 && row["outcome"] == "completed" && row["failure"].is_null());
                assert!(row["reported_total"].is_null() && row["charged"].is_null());
                assert!(row["live_revision"] == revision.live && row["saved_revision"] == revision.saved);
            }
            ("client_response", "head") => assert!(row["status"] == status),
            (_, "delivery") => assert!(row["terminal"] == "eof"),
            _ => (),
        }
    }
    assert!(rows.next().is_none(), "extra facts after HTTP EOF for {route}");
    uuid::Uuid::parse_str(id).unwrap()
}
