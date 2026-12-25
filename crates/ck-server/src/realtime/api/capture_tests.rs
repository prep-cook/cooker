//! Request-log capture of the live call and hangup (Go live.go:309 and
//! capabilities.go:155): the request log a real request-logging stack writes, with the
//! fields Go's call sites pass (provider `codex`, `Auth.AccountInfo`,
//! `headersForLogging`, `callResponseHeaders`).

use std::path::Path;
use std::time::Duration;

use axum::extract::Request;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::IntoResponse;

use super::*;

async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// The upstream: calls answer 201 with a call ID and response headers request logs keep
/// or drop; hangups answer 200 with a JSON body.
async fn upstream() -> String {
    serve(axum::Router::new().fallback(|request: Request| async move {
        if request.uri().path().ends_with("/hangup") {
            let mut response = (StatusCode::OK, r#"{"ok":true}"#).into_response();
            response
                .headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
            return response;
        }
        let mut response = (StatusCode::CREATED, "v=0\r\no=upstream-answer\r\n").into_response();
        let h = response.headers_mut();
        h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/sdp"));
        h.insert(header::LOCATION, HeaderValue::from_static("/v1/live/call-123"));
        h.insert("x-request-id", HeaderValue::from_static("req-1"));
        h.append("openai-request-id", HeaderValue::from_static("oa-1"));
        h.append("openai-request-id", HeaderValue::from_static("oa-2"));
        h.insert("x-other", HeaderValue::from_static("not-logged"));
        response
    }))
    .await
}

/// A server with request logging on, writing into `dir`.
async fn start(_dir: &Path, upstream_url: &str) -> String {
    // OBS-1 will attach its logger with `_dir` as the private output directory.
    let rt = capture_runtime(upstream_url).await;
    serve(crate::router(rt)).await
}

fn mock_executor(upstream_url: &str) -> ck_provider::codex::CodexExecutor {
    ck_provider::codex::CodexExecutor::with_client(
        wreq::Client::new(),
        ck_provider::codex_oauth::CodexOAuth::new(wreq::Client::new()),
    )
    .with_live_endpoints(format!("{upstream_url}/calls"), format!("{upstream_url}/v1"))
}

fn mock_document() -> serde_json::Value {
    serde_json::json!({
        "type": "codex", "access_token": "oauth-token", "email": " voice@example.com ",
        "account_id": "acct-1",
    })
}

async fn capture_runtime(upstream_url: &str) -> Arc<Runtime> {
    let executor = mock_executor(upstream_url);
    let meta = mock_document();
    let credential = ck_provider::credential::Credential::from_file(
        Path::new("/fake"),
        Path::new("/fake/codex-voice.json"),
        meta.as_object().unwrap().clone(),
    )
    .unwrap();
    crate::realtime::fixture::realtime_test_runtime(
        ck_config::Config::parse("observability: {logs: {request-log: true}}\n").unwrap(),
        vec![credential],
        executor,
    )
    .await
}

/// The log whose text contains `marker`, once completely written (it ends with the
/// downstream response and stops changing).
async fn log_with(dir: &Path, marker: &str) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            if entry.path().extension().is_some_and(|e| e == "log")
                && let Ok(text) = std::fs::read_to_string(entry.path())
                && text.contains(marker)
                && text.contains("=== RESPONSE ===")
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
                if std::fs::read_to_string(entry.path()).is_ok_and(|again| again == text) {
                    return text;
                }
            }
        }
        assert!(tokio::time::Instant::now() < deadline, "no request log with {marker:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The text of one `=== name ===` section, up to the next section.
fn section<'a>(log: &'a str, name: &str) -> &'a str {
    let start = log
        .find(&format!("=== {name} ==="))
        .unwrap_or_else(|| panic!("no {name} in {log}"));
    let rest = &log[start..];
    let end = rest[4..].find("\n=== ").map_or(rest.len(), |i| i + 4);
    &rest[..end]
}

#[tokio::test]
#[ignore = "OBS-1: request capture and SDP-redacting spool are not installed"]
async fn call_and_hangup_are_captured_like_go() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let upstream_url = upstream().await;
    let proxy = start(dir, &upstream_url).await;
    let body = r#"{"sdp":"v=0","session":{"model":"gpt-live-1-codex"}}"#;
    let response = wreq::Client::new()
        .post(format!("{proxy}/v1/live"))
        .header("content-type", "application/json")
        .header("x-oai-attestation", "attestation-secret")
        .header("openai-alpha", "quicksilver=v2")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 201);

    let log = log_with(dir, "URL: /v1/live\n").await;
    let request = section(&log, "API REQUEST 1");
    assert!(request.contains("Upstream URL: <redacted url>\n"), "{request}");
    assert!(request.contains("HTTP Method: POST\n"), "{request}");
    // AccountInfo: OAuth; the e-mail label prints as the placeholder.
    assert!(
        request.contains("Auth: provider=codex, auth_id=codex-voice.json, <redacted url>\n"),
        "{request}"
    );
    // headersForLogging keeps the header and hides its value; the bearer is masked.
    assert!(request.contains("X-Oai-Attestation: [REDACTED]\n"), "{request}");
    // The downstream HEADERS section logs the client's own headers, as in Go.
    assert!(
        !request.contains("attestation-secret") && !request.contains("oauth-token"),
        "{request}"
    );
    assert!(request.contains("Chatgpt-Account-Id: acct-1\n"), "{request}");
    assert!(request.contains("Openai-Alpha: quicksilver=v2\n"), "{request}");
    assert!(request.contains("Content-Type: application/json\n"), "{request}");
    // The body sent upstream: the model rewritten for Codex.
    let sent = &request[request.find("\nBody:\n").unwrap() + 7..];
    assert!(sent.starts_with(r#"{"sdp":"v=0","session":{"model":"#), "{sent}");
    let answer = section(&log, "API RESPONSE 1");
    assert!(answer.contains("Status: 201\n"), "{answer}");
    for line in [
        "Content-Type: application/sdp\n",
        "Location: /v1/live/call-123\n",
        "X-Request-Id: req-1\n",
        // Go's `Header.Add` canonicalizes the name.
        "Openai-Request-Id: oa-1\n",
        "Openai-Request-Id: oa-2\n",
    ] {
        assert!(answer.contains(line), "{line:?} in {answer}");
    }
    assert!(
        !answer.contains("X-Other") && !answer.contains("not-logged"),
        "{answer}"
    );
    assert!(answer.contains("Body:\nv=0\r\no=upstream-answer"), "{answer}");

    let hangup = wreq::Client::new()
        .post(format!("{proxy}/v1/realtime/calls/call-123/hangup"))
        .header("content-type", " application/json ")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(hangup.status().as_u16(), 200);
    let log = log_with(dir, "/hangup").await;
    let request = section(&log, "API REQUEST 1");
    assert!(request.contains("Upstream URL: <redacted url>\n"), "{request}");
    assert!(request.contains("HTTP Method: POST\n"), "{request}");
    assert!(
        request.contains("Auth: provider=codex, auth_id=codex-voice.json"),
        "{request}"
    );
    assert!(request.contains("Content-Type: application/json\n"), "{request}");
    assert!(request.contains("\nBody:\n{}"), "{request}");
    let answer = section(&log, "API RESPONSE 1");
    assert!(answer.contains("Status: 200\n"), "{answer}");
    assert!(answer.contains("Body:\n{\"ok\":true}"), "{answer}");
}

/// `RecordAPIResponseError` when the upstream cannot be reached.
#[tokio::test]
#[ignore = "OBS-1: request capture and SDP-redacting spool are not installed"]
async fn transport_errors_are_captured() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let proxy = start(dir, "http://127.0.0.1:9").await;
    let response = wreq::Client::new()
        .post(format!("{proxy}/v1/live"))
        .header("content-type", "application/json")
        .body(r#"{"sdp":"v=0"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 502);
    let log = log_with(dir, "URL: /v1/live\n").await;
    let answer = section(&log, "API RESPONSE 1");
    assert!(answer.contains("\nError: "), "{answer}");
    assert!(!answer.contains("Status:"), "{answer}");
}

#[tokio::test]
async fn configured_capture_stays_inert_until_obs_1() {
    const OFFER: &str = "v=0\r\na=ice-pwd:private-fixture-offer\r\n";
    const ANSWER: &str = "v=0\r\na=ice-pwd:private-fixture-answer\r\n";
    const HEADER: &str = "private-fixture-request-header";
    #[derive(Clone, Default)]
    struct Log(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    fn assert_absent(bytes: &[u8]) {
        for marker in ["private-fixture-offer", "private-fixture-answer", HEADER] {
            assert!(!bytes.windows(marker.len()).any(|w| w == marker.as_bytes()));
        }
    }
    fn assert_files(dir: &Path) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let ty = entry.file_type().unwrap();
            if ty.is_dir() {
                assert_files(&entry.path());
            } else if ty.is_file() {
                assert_absent(&std::fs::read(entry.path()).unwrap());
            }
        }
    }

    let log = Log::default();
    let writer = log.clone();
    let _subscriber = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_max_level(tracing::Level::TRACE)
            .finish(),
    );
    let up = serve(axum::Router::new().fallback(|body: axum::body::Bytes| async move {
        let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(request["sdp"].as_str().unwrap().trim(), OFFER.trim());
        (
            StatusCode::CREATED,
            [("content-type", "application/sdp"), ("location", "/v1/live/call-123")],
            ANSWER,
        )
    }))
    .await;
    let rt = capture_runtime(&up).await;
    assert_eq!(
        rt.config().document["observability"]["logs"]["request-log"].as_bool(),
        Some(true)
    );
    let app = crate::observability::api::router(&rt, crate::router(rt.clone()));
    let proxy = serve(app).await;
    let response = wreq::Client::new()
        .post(format!("{proxy}/v1/live?model=gpt-realtime"))
        .header("content-type", "application/sdp")
        .header("x-request-marker", HEADER)
        .body(OFFER)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 201);
    assert_eq!(response.text().await.unwrap().trim(), ANSWER.trim());
    let bytes = log.0.lock().unwrap();
    assert!(String::from_utf8_lossy(&bytes).contains("/v1/live"));
    assert_absent(&bytes);
    assert_files(rt.realtime_fixture.as_ref().unwrap()._directory.path());
}

// Uses the same private catalog files and first-import path as the slice-route service.
#[path = "../../../../cooker/tests/support/catalog_sources.rs"]
mod mounted_catalog;

mod mounted;
mod provider_rejection;
mod realtime_calls_success;
mod sdp_redaction;

const CALL: &str = "/v1/live";
const HANGUP: &str = "/v1/realtime/calls/call-123/hangup";

async fn assert_guarded_read_allowed(client: &wreq::Client, proxy: &str) {
    let auth = client
        .get(format!("{proxy}/admin/v0/logs/errors"))
        .bearer_auth(mounted::ADMIN)
        .send()
        .await
        .unwrap();
    assert_eq!(auth.status().as_u16(), 200, "guarded management read");
}

/// One call, then its hangup, both delivered with the upstream's bytes.
async fn deliver_call_and_hangup(client: &wreq::Client, proxy: &str) {
    let call = client
        .post(format!("{proxy}{CALL}"))
        .bearer_auth(mounted::KEY)
        .header("content-type", "application/json")
        .header("x-oai-attestation", "attestation-secret")
        .header("openai-alpha", "quicksilver=v2")
        .body(r#"{"sdp":"v=0","session":{"model":"gpt-live-1-codex"}}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(call.status().as_u16(), 201);
    assert!(call.bytes().await.unwrap().as_ref() == b"v=0\r\no=upstream-answer\r\n");
    let hangup = client
        .post(format!("{proxy}{HANGUP}"))
        .bearer_auth(mounted::KEY)
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(hangup.status().as_u16(), 200);
    assert!(hangup.bytes().await.unwrap().as_ref() == br#"{"ok":true}"#);
}

/// Reads each capture's export by its ID, waiting out the writer's 404.
async fn read_back_exports(client: &wreq::Client, proxy: &str, ids: [String; 2]) -> Vec<wreq::Response> {
    let mut exports = Vec::new();
    for id in ids {
        let url = format!("{proxy}/admin/v0/logs/requests/{id}");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let response = client.get(&url).bearer_auth(mounted::ADMIN).send().await.unwrap();
            if response.status().as_u16() != 404 || tokio::time::Instant::now() >= deadline {
                exports.push(response);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    exports
}

fn report_readback(exports: &[wreq::Response]) {
    let count = |leaf| {
        std::fs::read_dir(Path::new("/data/observations").join(leaf))
            .unwrap()
            .count()
    };
    eprintln!(
        "WITNESS authorized_readback call={} hangup={} committed={} stage={} epoch=ready durable_quota_unchanged=true",
        exports[0].status().as_u16(),
        exports[1].status().as_u16(),
        count("committed"),
        count("stage")
    );
}

/// One attempt, one result and one delivery, in order, holding only structural facts.
async fn assert_structural_export(export: wreq::Response, route: &str) {
    use crate::observability::capture::projection::Record;
    use serde_json::Value;
    assert!(export.headers().get("content-type").unwrap() == "application/x-ndjson");
    let text = export.text().await.unwrap();
    let mut rows = text
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).expect("invalid structured line"));
    let envelope = rows.next().unwrap();
    assert!(
        envelope.as_object().is_some_and(|o| o.len() == 4)
            && envelope["schema"] == "obs1.v1"
            && envelope["method"] == "POST"
            && envelope["route"] == route
            && envelope["capture_id"]
                .as_str()
                .is_some_and(|id| id.len() == 32 && uuid::Uuid::parse_str(id).is_ok())
    );
    let mut attempts = 0;
    let mut results = 0;
    let mut delivery = 0;
    for (i, mut row) in rows.enumerate() {
        assert!(delivery == 0 && row.as_object_mut().unwrap().remove("seq") == Some(Value::from(i + 1)));
        // Round trip through the closed record vocabulary: serde drops unknown fields.
        let typed = serde_json::from_value::<Record>(row.clone()).unwrap_or_else(|_| panic!("nonstructural fact"));
        assert!(serde_json::to_value(typed).unwrap() == row, "extra fields in export");
        match row["kind"].as_str() {
            Some("gateway_attempt") => {
                attempts += 1;
                assert!(row["attempt"] == 1 && row["view"] == "upstream_request" && row["physical_sends"] == "unknown");
                if route == CALL {
                    // The existing session-model rewrite survives JSON SDP replacement.
                    let selected = row["selected_model"]["ordinal"].as_u64().unwrap();
                    let wire = &row["outbound_model"];
                    assert!(
                        selected > 0 && (wire.as_u64() == Some(selected) || wire["ordinal"].as_u64() == Some(selected))
                    );
                } else {
                    // Pinned hangup forwards an opaque body, not a typed model carrier.
                    assert!(row["outbound_model"] == "unavailable");
                }
            }
            Some("attempt_result") => {
                results += 1;
                assert!(row["attempt"] == 1 && row["outcome"] == "completed");
            }
            Some("delivery") => {
                delivery += 1;
                assert!(row["terminal"] == "eof");
            }
            _ => (),
        }
    }
    assert_eq!((attempts, results, delivery), (1, 1, 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires isolated private /data, loopback, and the pinned Cooker binary"]
async fn mounted_call_and_hangup_structural_readback() {
    let mounted::Mounted {
        rt,
        quota_dir,
        epoch,
        proxy,
        mut ids,
        stop,
        serving,
        writer,
    } = mounted::start(upstream().await).await;
    let dispatcher = rt.observation.get().unwrap();
    let client = wreq::Client::new();
    assert_guarded_read_allowed(&client, &proxy).await;
    let quota = rt.control.quota();
    assert_eq!(quota.balance("realtime-issuer"), Some(100));
    let revision = quota.revisions().live;
    let quota_path = quota_dir.join("quota.json");
    let initial_quota = std::fs::read(&quota_path).unwrap();
    deliver_call_and_hangup(&client, &proxy).await;
    assert_eq!(quota.balance("realtime-issuer"), Some(100));
    assert_eq!(quota.revisions().live, revision);
    assert!(
        dispatcher.snapshot() == Some(epoch),
        "capture epoch changed during workflow"
    );
    assert!(initial_quota == std::fs::read(&quota_path).unwrap());
    let ids = [ids.try_recv().unwrap(), ids.try_recv().unwrap()];
    assert!(ids[0] != ids[1] && ids.iter().all(|id| uuid::Uuid::parse_str(id).is_ok()));
    eprintln!("WITNESS guarded read 200; delivered call 201 and pinned hangup 200; balance 100, revision unchanged");
    let exports = read_back_exports(&client, &proxy, ids).await;
    assert!(
        dispatcher.snapshot() == Some(epoch),
        "capture epoch lost during readback"
    );
    report_readback(&exports);
    assert_eq!(
        exports.iter().map(|r| r.status().as_u16()).collect::<Vec<_>>(),
        [200, 200],
        "authorized structured call and pinned hangup exports after delivery"
    );
    for (export, route) in exports.into_iter().zip([CALL, "/v1/realtime/calls/{call_id}/hangup"]) {
        assert_structural_export(export, route).await;
    }
    stop.send(()).unwrap();
    serving.await.unwrap().unwrap();
    writer.shutdown().await.unwrap();
}
