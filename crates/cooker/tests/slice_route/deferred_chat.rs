//! Deferred Chat HTTP contract; wire fixtures from ck-translate/tests/exec_xai_deferred.rs.
use super::*;
use std::io::Write;
use std::net::TcpStream;

const CREATE: &str = r#"{"model": "client-grok", "messages":[{"role":"user","content":"hi"}],"deferred":true}"#;
const ACCEPTED: &str = "{ \"request_id\" : \"chat/one\", \"usage\": {\"total_tokens\":50} }\n";
const COMPLETE: &str = " \n{\"id\":\"chat/one\",\"model\":\"grok\",\"choices\":[{\"index\":0,\"message\":{\"role\":\"assistant\",\"content\":\"ok\"},\"finish_reason\":\"stop\"}], \"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5},\"extra\":true}\n";
const WITHOUT_USAGE: &str = r#"{"choices":[], "usage":null}"#;
const POLL: &str = "/v1/chat/deferred-completion/chat%2Fone";
const MANAGER: &str = "deferred-fixture-manager";

fn start(xai: &Mock, other: &Mock) -> Service {
    start_with_balance(xai, other, 100)
}

fn start_with_balance(xai: &Mock, other: &Mock, balance: u64) -> Service {
    let mut service = Service::with_config_in(std::path::Path::new("/var/tmp"), |port, data| {
        format!(
            r#"server: {{host: 127.0.0.1, port: {port}}}
management: {{secret-key: {MANAGER}}}
observability: {{usage: {{usage-statistics-enabled: true}}}}
access:
  control-keys:
    - {{ref: demo, key: {CLIENT_KEY}}}
    - {{ref: other, key: {UNINITIALIZED_KEY}}}
quota:
  directory: {}
routing:
  providers:
    order: [ordinary, native, alternate]
  retry:
    request-retry: 2
load-balancers:
  - name: client-grok
    targets: [ordinary/*]
api-keys:
  openai-compatibility:
    - name: ordinary
      base-url: {}
      keys: [{{api-key: ordinary-key}}]
      models: [{{name: ordinary-model, alias: client-grok}}]
  xai:
    - name: native
      base-url: {}
      keys: [{{api-key: xai-key}}]
      models: [{{name: grok-4, alias: client-grok}}]
      request-scoped-errors:
        - {{status: 500, match: [boom], action: continue}}
    - name: alternate
      base-url: {}
      keys: [{{api-key: alternate-key}}]
      models: [{{name: grok-4, alias: client-grok}}]
"#,
            data.display(),
            other.base_url(),
            xai.base_url(),
            other.base_url(),
        )
    });
    service.quota_init(balance);
    service.quota_init_for("other", 20);
    service.start();
    assert!(service.root.join("cooker.db").is_file());
    service
}

fn reconfigure(s: &Service, operation: serde_json::Value) {
    let exported = poll(s.port, "/admin/v0/config/export", MANAGER);
    assert_eq!(exported.status, 200, "{}", exported.body);
    let etag = header(&exported.head, "etag").unwrap();
    let changed = http::post_to(
        s.port,
        "/admin/v0/config/apply",
        Some(MANAGER),
        &[("If-Match", &etag)],
        &serde_json::json!({"ops": [operation]}).to_string(),
    );
    assert_eq!(changed.status, 200, "{}", changed.body);
}

fn poll(port: u16, path: &str, key: &str) -> Response {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {key}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let (head, body) = http::read_message(&mut stream).unwrap_or_else(|| panic!("no response for {path}"));
    http::parse(head, body)
}

fn assert_job_usage(port: u16) {
    let path = "/admin/v0/usage/queue/drain?count=10";
    let usage = http::post_to(port, path, Some(MANAGER), &[], "");
    assert_eq!(usage.status, 200, "{}", usage.body);
    let records: Vec<serde_json::Value> = serde_json::from_value(usage.json()["records"].take()).unwrap();
    assert_eq!(records.len(), 6, "{records:?}");
    let charged: Vec<_> = records
        .iter()
        .filter(|r| r["tokens"]["total_tokens"].as_u64().unwrap_or(0) > 0)
        .collect();
    assert_eq!(charged.len(), 1, "{charged:?}");
    assert_eq!(charged[0]["tokens"]["total_tokens"], 5);
    assert_eq!(charged[0]["endpoint"], "GET /v1/chat/deferred-completion/{request_id}");
    assert_eq!(charged[0]["target"], "native/grok-4");
    assert_eq!(charged[0]["control_ref"], "demo");
}

#[test]
fn deferred_chat_http_pins_job_and_charges_concurrent_completions_once() {
    let xai = Mock::start(vec![
        Reply::Json(200, ACCEPTED.into()),
        Reply::Json(202, String::new()),
        Reply::Json(200, WITHOUT_USAGE.into()),
        Reply::Json(200, COMPLETE.into()),
        Reply::Json(200, COMPLETE.into()),
        Reply::Json(200, COMPLETE.into()),
    ]);
    let other = Mock::start(vec![]);
    let mut service = start(&xai, &other);
    let port = service.port;
    let created = http::post(port, Some(CLIENT_KEY), CREATE);
    assert_eq!((created.status, created.body.as_str()), (200, ACCEPTED));
    assert_eq!(service.remaining(), 100);
    let denied = poll(port, POLL, UNINITIALIZED_KEY);
    let unknown = poll(port, "/v1/chat/deferred-completion/unknown", CLIENT_KEY);
    let not_found = r#"{"error":{"message":"Deferred completion not found or expired.","type":"invalid_request_error","param":null,"code":null}}"#;
    assert_eq!((denied.status, denied.body.as_str()), (404, not_found));
    assert_eq!((unknown.status, unknown.body), (denied.status, denied.body));
    assert_eq!(poll(port, POLL, "invalid-key").status, 401);
    assert_eq!(xai.seen().len(), 1);
    assert_eq!(service.quota()["records"]["other"]["remaining"], 20);

    let pending = poll(port, POLL, CLIENT_KEY);
    assert_eq!((pending.status, pending.body.as_str()), (202, ""));
    assert!(header(&pending.head, super::stream_resume::STREAM).is_none());
    assert_eq!(
        header(&pending.head, "content-type").as_deref(),
        Some("application/json")
    );
    assert!(header(&pending.head, "transfer-encoding").is_none());
    let unreported = poll(port, POLL, CLIENT_KEY);
    assert_eq!((unreported.status, unreported.body.as_str()), (200, WITHOUT_USAGE));
    assert_eq!(service.remaining(), 100);

    xai.rendezvous(5);
    let one = thread::spawn(move || poll(port, POLL, CLIENT_KEY));
    let two = poll(port, POLL, CLIENT_KEY);
    for completed in [one.join().unwrap(), two] {
        assert_eq!((completed.status, completed.body.as_str()), (200, COMPLETE));
    }
    service.wait_remaining(95);
    let revision = service.revision();
    let repeated = poll(port, POLL, CLIENT_KEY);
    assert_eq!((repeated.status, repeated.body.as_str()), (200, COMPLETE));
    assert_eq!(service.revision(), revision);
    let seen = xai.seen();
    assert_eq!(seen.len(), 6);
    assert_eq!(seen[0].path, "/v1/chat/completions");
    assert_eq!(seen[0].body, CREATE.replace("client-grok", "grok-4"));
    for call in &seen[1..] {
        assert_eq!(call.path, POLL);
        assert_eq!(call.auth.as_deref(), Some("Bearer xai-key"));
        assert!(call.body.is_empty());
    }
    assert!(other.seen().is_empty());
    assert_job_usage(port);

    // A non-boolean deferred field must not turn an ordinary request into an xAI job.
    for deferred in ["false", "\"true\""] {
        let ordinary = http::post(port, Some(CLIENT_KEY), &CREATE.replace("true", deferred));
        assert_eq!(ordinary.status, 200, "{}", ordinary.body);
    }
    assert_eq!(other.seen().len(), 2);
    service.wait_remaining(81);
    assert!(service.terminate().success());
    assert_eq!(service.remaining(), 81);
}

#[test]
fn deferred_chat_http_rechecks_credential_after_config_publication() {
    let xai = Mock::start(vec![
        Reply::Json(200, ACCEPTED.into()),
        Reply::Json(200, COMPLETE.into()),
    ]);
    let other = Mock::start(vec![]);
    let mut service = start(&xai, &other);
    assert_eq!(http::post(service.port, Some(CLIENT_KEY), CREATE).body, ACCEPTED);
    // Remap the stored provider model as an alias. Poll must not resolve it again.
    reconfigure(
        &service,
        serde_json::json!({"op":"put", "kind":"provider", "id":"native", "spec":{
            "type":"xai", "base-url":xai.base_url(), "keys":[{"api-key":"xai-key"}],
            "models":[{"name":"changed", "alias":"grok-4"}]
        }}),
    );
    let completed = poll(service.port, POLL, CLIENT_KEY);
    assert_eq!((completed.status, completed.body.as_str()), (200, COMPLETE));
    service.wait_remaining(95);

    // Revoke the bound credential. The alternate xAI account still serves the original model.
    reconfigure(
        &service,
        serde_json::json!({"op":"delete", "kind":"provider", "id":"native"}),
    );
    let revoked = poll(service.port, POLL, CLIENT_KEY);
    assert_eq!(revoked.status, 503, "{}", revoked.body);
    assert_eq!(xai.seen().len(), 2);
    assert!(other.seen().is_empty());
    assert!(service.terminate().success());
    assert_eq!(service.remaining(), 95);
}

#[test]
fn deferred_chat_http_shares_body_and_quota_admission() {
    let xai = Mock::start(vec![
        Reply::Json(200, ACCEPTED.into()),
        Reply::Json(200, COMPLETE.into()),
    ]);
    let other = Mock::start(vec![]);
    let mut service = start_with_balance(&xai, &other, 5);
    // Plain valid JSON with Content-Encoding would use the baseline JSON fallback.
    let invalid = || {
        http::post_to(
            service.port,
            "/v1/chat/completions",
            Some(CLIENT_KEY),
            &[("Content-Encoding", "zstd")],
            "{",
        )
    };
    let malformed = invalid();
    assert_eq!(malformed.status, 400, "{}", malformed.body);
    assert!(xai.seen().is_empty());
    assert_eq!(http::post(service.port, Some(CLIENT_KEY), CREATE).body, ACCEPTED);
    assert_eq!(poll(service.port, POLL, CLIENT_KEY).body, COMPLETE);
    let create_refused = invalid();
    let poll_refused = poll(service.port, POLL, CLIENT_KEY);
    for response in [create_refused, poll_refused] {
        assert_eq!(response.status, 429, "{}", response.body);
        assert_eq!(response.json()["error"]["code"], "insufficient_quota");
    }
    assert_eq!(xai.seen().len(), 2);
    assert!(other.seen().is_empty());
    assert!(service.terminate().success());
    assert_eq!(service.remaining(), 0);
}

#[test]
fn deferred_chat_http_does_not_repeat_a_sent_create() {
    let xai = Mock::start(vec![Reply::Json(500, BOOM.into())]);
    let other = Mock::start(vec![]);
    let service = start(&xai, &other);
    let answer = http::post(service.port, Some(CLIENT_KEY), CREATE);
    assert_eq!(answer.status, 500, "{}", answer.body);
    assert_eq!(xai.seen().len(), 1);
    assert!(other.seen().is_empty());
    xai.push(Reply::Json(
        200,
        r#"{"request_id":7,"usage":{"total_tokens":100}}"#.into(),
    ));
    let malformed = http::post(service.port, Some(CLIENT_KEY), CREATE);
    assert_eq!(malformed.status, 502, "{}", malformed.body);
    assert_eq!(xai.seen().len(), 2);
    assert!(other.seen().is_empty());
    assert_eq!(service.remaining(), 100);
}
