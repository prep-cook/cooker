//! HTTP replay/accounting proof through the same shipped router as Chat.

use super::*;

const MODEL: &str = "claude-sonnet-4-5-20250929";
const PUBLIC: &str = "claude-public";
const MANAGEMENT_KEY: &str = "dummy-observability-management";
const USAGE_QUEUE: &str = "/admin/v0/usage/queue/drain?count=10";
const UPLOAD: &str = r#"{"model":"claude-public","max_tokens":128,"system":"native instruction","stream":true,"messages":[{"role":"user","content":"hi"}]}"#;

fn messages(s: &Service, body: &str) -> Response {
    http::post_to(
        s.port,
        "/v1/messages",
        None,
        &[("x-api-key", CLIENT_KEY), ("anthropic-version", "2023-06-01")],
        body,
    )
}

fn usage_queue(s: &Service, headers: &[(&str, &str)]) -> Response {
    super::management_http::request(s.port, "POST", USAGE_QUEUE, &format!("127.0.0.1:{}", s.port), headers)
}
fn usage_records(s: &Service) -> Vec<serde_json::Value> {
    records_from(usage_queue(
        s,
        &[("Authorization", &format!("Bearer {MANAGEMENT_KEY}"))],
    ))
}
fn records_from(reply: Response) -> Vec<serde_json::Value> {
    assert_eq!(reply.status, 200, "{}", reply.body);
    serde_json::from_value(reply.json()["records"].take()).unwrap()
}
fn start(mock: &Mock) -> Service {
    start_with(&format!(
        "api-keys:\n  claude:\n    - name: mock-claude\n      base-url: {}\n      keys:\n        - api-key: {UPSTREAM_KEY}\n          models:\n            - name: {MODEL}\n              alias: {PUBLIC}\n              is-compat: true\n              force-mapping: true\n",
        mock.base_url().trim_end_matches("/v1"),
    ))
}
fn start_with(tail: &str) -> Service {
    let mut service = Service::with_config_in(std::path::Path::new("/var/tmp"), |port, data| {
        format!(
            "server:\n  host: 127.0.0.1\n  port: {port}\nmanagement: {{secret-key: {MANAGEMENT_KEY}}}\nobservability: {{usage: {{usage-statistics-enabled: true}}}}\naccess:\n  control-keys:\n    - ref: demo\n      key: {CLIENT_KEY}\nquota:\n  directory: {}\n{tail}",
            data.display(),
        )
    });
    service.quota_init(100);
    service.start();
    service
}

#[test]
fn anthropic_http_uses_chat_upstream_and_keeps_the_messages_contract() {
    let mock = Mock::start(vec![mock::completion(7)]);
    let mut service = start_with(&upstreams(&[up_a(&mock)]));
    let reply = messages(
        &service,
        r#"{"model":"fast","max_tokens":32,"messages":[{"role":"user","content":"hello"}]}"#,
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    let body: serde_json::Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(body["type"], "message");
    assert_eq!(body["content"][0]["text"], "Hello");
    assert_eq!(body["stop_reason"], "end_turn");
    assert_eq!(body["usage"]["input_tokens"], 5);
    assert_eq!(body["usage"]["output_tokens"], 2);
    let seen = mock.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/v1/chat/completions");
    let sent = upstream_body(&seen[0]);
    assert_eq!(sent["model"], "model-a");
    assert_eq!(sent["messages"][0]["role"], "user");
    assert!(sent["messages"][0]["content"].to_string().contains("hello"));
    let records = usage_records(&service);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["tokens"]["total_tokens"], 7);
    assert_eq!(records[0]["public_route"], "fast");
    assert_eq!(records[0]["target"], "up-a/model-a");
    assert!(service.terminate().success());
    assert_eq!(service.remaining(), 93);
}

/// The client gets the stream under the public name, with the upstream's content.
fn assert_client_stream(reply: &Response, service: &Service) {
    assert_eq!(reply.status, 200, "{}\n{}\n{}", reply.head, reply.body, service.log());
    assert_eq!(
        header(&reply.head, "content-type").as_deref(),
        Some("text/event-stream")
    );
    assert_eq!(header(&reply.head, "access-control-allow-origin").as_deref(), Some("*"));
    assert!(reply.body.contains("event: message_stop"), "{}", reply.body);
    assert!(reply.body.contains(r#""text":"hello""#), "{}", reply.body);
    assert!(reply.body.contains(r#""model":"claude-public""#), "{}", reply.body);
    assert!(reply.body.contains(r#""output_tokens":7"#), "{}", reply.body);
}

fn assert_upstream_request(mock: &Mock) {
    assert_eq!(mock.seen().len(), 1);
    assert_eq!(mock.seen()[0].path.split('?').next(), Some("/v1/messages"));
    let sent = upstream_body(&mock.seen()[0]);
    assert_eq!(sent["model"], MODEL);
    let system = sent["system"].to_string();
    assert!(system.contains("native instruction"), "{system}");
}

/// Exactly one attempt line, charged with the reported usage; returns it.
fn settled_attempt(service: &Service) -> String {
    let lines = attempts(service, 1);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(field(&lines[0], "route").as_deref(), Some(PUBLIC));
    assert_eq!(
        field(&lines[0], "target").as_deref(),
        Some(format!("mock-claude/{MODEL}").as_str())
    );
    assert_eq!(number(&lines[0], "usage"), 17);
    assert_eq!(number(&lines[0], "charged"), 17);
    lines[0].clone()
}

/// The usage queue refuses strangers, unmarked cookies and foreign origins; a signed-in
/// dashboard reads it.
fn dashboard_usage_records(service: &Service) -> Vec<serde_json::Value> {
    assert_eq!(usage_queue(service, &[]).status, 401);
    assert_eq!(usage_queue(service, &[("Authorization", "Bearer wrong")]).status, 401);
    let origin = format!("http://127.0.0.1:{}", service.port);
    let signed = http::post_to(
        service.port,
        "/admin/v0/session",
        Some(MANAGEMENT_KEY),
        &[("Origin", &origin)],
        "{}",
    );
    assert_eq!(signed.status, 204);
    let set_cookie = header(&signed.head, "Set-Cookie").unwrap();
    let cookie = set_cookie.split(';').next().unwrap();
    assert_eq!(
        usage_queue(service, &[("Cookie", cookie), ("Origin", &origin)]).status,
        403
    );
    assert_eq!(
        usage_queue(
            service,
            &[
                ("Cookie", cookie),
                ("X-Ck-Dashboard", "true"),
                ("Origin", "http://outside.invalid"),
            ],
        )
        .status,
        403,
    );
    records_from(usage_queue(
        service,
        &[("Cookie", cookie), ("X-Ck-Dashboard", "true"), ("Origin", &origin)],
    ))
}

fn assert_usage_record(records: &[serde_json::Value], line: &str) {
    assert_eq!(records.len(), 1, "expected one usage record: {records:?}");
    let record = &records[0];
    assert_eq!(record["tokens"]["total_tokens"], 17);
    assert_eq!(record["token_breakdown"]["total_tokens"], 17);
    assert_eq!(record["token_breakdown"]["input"]["uncached_tokens"], 5);
    assert_eq!(record["token_breakdown"]["input"]["cache_read_tokens"], 3);
    assert_eq!(record["token_breakdown"]["input"]["cache_write_tokens"], 2);
    assert_eq!(record["tokens"]["output_tokens"], 7);
    assert_eq!(record["public_route"], PUBLIC);
    assert_eq!(record["target"], format!("mock-claude/{MODEL}"));
    assert_eq!(record["attempt"], 1);
    assert_eq!(record["request_id"].as_str(), field(line, "request_id").as_deref());
    assert_eq!(record["control_ref"], "demo");
    assert_eq!(record["api_key"], "demo");
    assert!(record["response_headers"]["Content-Type"].is_array());
}

fn assert_no_secrets_in_log(service: &Service) {
    for secret in [CLIENT_KEY, UPSTREAM_KEY, MANAGEMENT_KEY, "msg_z", "Authorization"] {
        assert!(!service.log().contains(secret), "sensitive field in ordinary log");
    }
}

#[test]
fn anthropic_http_settles_the_reported_stream_once() {
    // Same upstream usage vector as exec_anthropic/replay.rs; no total is invented
    // from client framing. Later zero fields cannot erase earlier reported usage.
    let mock = Mock::start(vec![Reply::Sse {
        events: [
            r#"{"type":"message_start","message":{"id":"msg_z","type":"message","role":"assistant","model":"claude-sonnet-4-5-20250929","content":[],"usage":{"input_tokens":5,"output_tokens":1,"cache_read_input_tokens":3,"cache_creation_input_tokens":2}}}"#,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":0,"output_tokens":7,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}"#,
            r#"{"type":"message_stop"}"#,
        ].map(str::to_owned).to_vec(),
        hold_before: None,
        truncate: false,
    }]);
    let mut service = start(&mock);
    let reply = messages(&service, UPLOAD);
    assert_client_stream(&reply, &service);
    assert_upstream_request(&mock);
    service.wait_remaining(83);
    let line = settled_attempt(&service);
    let records = dashboard_usage_records(&service);
    assert_usage_record(&records, &line);
    assert!(usage_records(&service).is_empty());
    assert_no_secrets_in_log(&service);
    assert!(service.terminate().success(), "{}", service.log());
    service.start();
    assert_eq!(service.remaining(), 83);
    assert!(service.terminate().success(), "{}", service.log());
}

#[test]
fn anthropic_http_buffers_a_message_and_refuses_a_truncated_stream() {
    let mock = Mock::start(vec![
        Reply::Json(200, r#"{"id":"msg_buffered","type":"message","role":"assistant","model":"claude-sonnet-4-5-20250929","content":[{"type":"text","text":"buffered"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":2,"output_tokens":3}}"#.into()),
        // Some compatibility providers send message_stop without a message_delta.
        Reply::Sse {
            events: vec![
                r#"{"type":"message_start","message":{"id":"msg_stop","type":"message","role":"assistant","model":"claude-sonnet-4-5-20250929","content":[]}}"#.into(),
                r#"{"type":"message_stop"}"#.into(),
            ],
            hold_before: None,
            truncate: false,
        },
        Reply::Sse {
            events: vec![
                r#"{"type":"message_start","message":{"id":"msg_zero","type":"message","role":"assistant","model":"claude-sonnet-4-5-20250929","content":[],"usage":{"input_tokens":0,"output_tokens":0,"cache_read_input_tokens":0}}}"#.into(),
                r#"{"type":"message_stop"}"#.into(),
            ],
            hold_before: None,
            truncate: false,
        },
        // Real EOF after message_start, never message_stop, and no usage to bill.
        Reply::Sse {
            events: vec![r#"{"type":"message_start","message":{"id":"msg_incomplete","type":"message","role":"assistant","model":"claude-sonnet-4-5-20250929","content":[]}}"#.into()],
            hold_before: None,
            truncate: false,
        },
    ]);
    let service = start(&mock);
    let reply = messages(&service, &UPLOAD.replace("\"stream\":true", "\"stream\":false"));
    assert_eq!(reply.status, 200, "{}", reply.body);
    let reply = reply.json();
    assert_eq!(reply["content"][0]["text"], "buffered");
    assert_eq!(reply["model"], PUBLIC);
    assert_eq!(reply["stop_reason"], "end_turn");
    assert_eq!(reply["usage"]["output_tokens"], 3);
    service.wait_remaining(95);

    let complete = messages(&service, UPLOAD);
    assert_eq!(complete.status, 200, "{}", complete.body);
    assert!(complete.body.contains("event: message_stop"), "{}", complete.body);
    let lines = attempts(&service, 2);
    assert_eq!(field(&lines[1], "usage").as_deref(), Some("unreported"));
    assert_eq!(number(&lines[1], "charged"), 0);

    let zero = messages(&service, UPLOAD);
    assert_eq!(zero.status, 200);
    assert!(zero.body.contains("event: message_stop"));
    let lines = attempts(&service, 3);
    assert_eq!(number(&lines[2], "usage"), 0);
    assert_eq!(number(&lines[2], "charged"), 0);
    let truncated = messages(&service, UPLOAD);
    assert!(!truncated.body.contains("event: message_stop"), "{}", truncated.body);
    let lines = attempts(&service, 4);
    assert_eq!(field(&lines[3], "usage").as_deref(), Some("unreported"));
    assert_eq!(number(&lines[3], "charged"), 0);
    assert_ne!(number(&lines[3], "status"), 200);

    assert_eq!(service.remaining(), 95);
    let records = usage_records(&service);
    assert_eq!(records.len(), 4);
    assert_eq!(records[0]["tokens"]["total_tokens"], 5);
    for record in [&records[1], &records[3]] {
        let tokens = record["tokens"].as_object().unwrap();
        assert!(!tokens.contains_key("total_tokens"));
        assert!(!tokens.contains_key("input_tokens"));
        assert!(!tokens.contains_key("output_tokens"));
        assert_eq!(tokens["cache_read_tokens_present"], false);
    }
    assert_eq!(records[1]["failed"], false);
    assert_eq!(records[3]["failed"], true);
    assert_eq!(records[2]["failed"], false);
    assert_eq!(records[2]["tokens"]["input_tokens"], 0);
    assert_eq!(records[2]["tokens"]["output_tokens"], 0);
    assert_eq!(records[2]["tokens"]["total_tokens"], 0);
    assert_eq!(records[2]["tokens"]["cache_read_tokens_present"], true);
}

#[test]
fn reported_failed_attempt_and_fallback_each_publish_once() {
    let Reply::Sse {
        mut events,
        hold_before,
        truncate,
    } = sse(Some(7))
    else {
        unreachable!();
    };
    let usage = events.iter_mut().find(|event| event.contains("total_tokens")).unwrap();
    let mut event: serde_json::Value = serde_json::from_str(usage).unwrap();
    event["usage"]["prompt_tokens_details"]["audio_tokens"] = serde_json::json!(2);
    *usage = event.to_string();
    let a = Mock::start(vec![usage_then_reset()]);
    let b = Mock::start(vec![Reply::Sse {
        events,
        hold_before,
        truncate,
    }]);
    let service = start_with(&two(ORDER, &a, &b));
    assert_done(&ask(&service, "fast", None, 0));
    assert_eq!((a.seen().len(), b.seen().len()), (1, 1));
    service.wait_remaining(90);
    let lines = attempts(&service, 2);
    assert_eq!(charges(&lines), [3, 7]);
    let records = usage_records(&service);
    assert_eq!(records.len(), 2);
    for (i, (record, line)) in records.iter().zip(&lines).enumerate() {
        assert_eq!(record["attempt"], i + 1);
        assert_eq!(record["public_route"], "fast");
        assert_eq!(record["target"].as_str(), field(line, "target").as_deref());
        assert_eq!(record["request_id"].as_str(), field(line, "request_id").as_deref());
        assert_eq!(record["tokens"]["total_tokens"], [3, 7][i]);
    }
    assert_eq!(records[0]["target"], "up-a/model-a");
    assert_eq!(records[1]["target"], "up-b/model-b");
    assert_eq!(records[0]["request_id"], records[1]["request_id"]);
    assert_ne!(records[0]["execution_id"], records[1]["execution_id"]);
    assert_eq!(records[0]["failed"], true);
    assert_eq!(records[0]["fail"]["status_code"], 500); // Baseline export for transport faults (no upstream status).
    assert_eq!(records[1]["failed"], false);
    assert_eq!(records[1]["dimensions"]["input_audio_tokens"], 2);
    assert!(records[1]["tokens"].get("input_audio_tokens").is_none());
    assert!(usage_records(&service).is_empty());
}

#[path = "par_http_claude.rs"]
mod par_http_claude;
#[path = "par_http_routes.rs"]
mod par_http_routes;

/// A Connect answer: the text "ok", usage of 11 uncached, 7 output, `write` cache-write and
/// 3 cache-read tokens, then the end frame.
const fn devin_frames(write: u8) -> [u8; 26] {
    [
        0, 0, 0, 0, 14, 0x1a, 2, b'o', b'k', 0x3a, 8, 0x10, 11, 0x18, 7, 0x20, write, 0x28, 3, //
        2, 0, 0, 0, 2, b'{', b'}',
    ]
}
const DEVIN_WRITE: &[u8] = &devin_frames(2);
const DEVIN_NO_WRITE: &[u8] = &devin_frames(0);

#[test]
fn devin_cache_writes_are_charged_once() {
    for (frames, write, total) in [(DEVIN_WRITE, 2, 23), (DEVIN_NO_WRITE, 0, 21)] {
        for stream in [false, true] {
            // The mock labels the body as audio; the Connect reader takes the bytes.
            let mock = Mock::start(vec![Reply::Audio {
                chunks: vec![frames],
                hold_before: None,
                truncate: false,
            }]);
            let mut service = start_with("");
            assert!(service.terminate().success(), "{}", service.log());
            let database = service.root.join("cooker.db");
            let (store, _) = cooker::load_config(&database, &service.config, cooker::FirstImport::Required).unwrap();
            let db = ck_server::store::credential_store::CredentialDb::initialize(store).unwrap();
            let credential = json!({
                "type": "devin", "api_key": "devin-session-token$fixture", "device_seed": "seed-1",
                "base_url": mock.base_url().trim_end_matches("/v1"),
            });
            db.save(
                &db.auth_dir().join("devin-fixture.json"),
                credential.to_string().as_bytes(),
            )
            .unwrap();
            drop(db);
            service.start();
            let body = format!(
                r#"{{"model":"devin/swe-2","max_tokens":32,"stream":{stream},"messages":[{{"role":"user","content":"hi"}}]}}"#
            );
            let reply = messages(&service, &body);
            assert_eq!(reply.status, 200, "{} {}", reply.body, service.log());
            let records = usage_records(&service);
            assert_eq!(records.len(), 1, "stream={stream} write={write}: {records:?}");
            assert_eq!(records[0]["tokens"]["total_tokens"], total, "stream={stream}");
            let input = &records[0]["token_breakdown"]["input"];
            assert_eq!(input["uncached_tokens"], 11, "stream={stream} write={write}");
            assert_eq!(input["cache_read_tokens"], 3);
            assert_eq!(input["cache_write_tokens"], write);
            assert!(service.terminate().success(), "{}", service.log());
            service.start();
            assert_eq!(service.remaining(), 100 - total, "stream={stream} write={write}");
            assert!(service.terminate().success(), "{}", service.log());
        }
    }
}
