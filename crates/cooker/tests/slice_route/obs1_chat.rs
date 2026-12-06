use super::*;

fn chat_observation_path(service: &Service) -> String {
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let id = loop {
        if let Some(id) = service
            .log()
            .lines()
            .rev()
            .filter(|l| l.contains("POST") && l.contains("/v1/chat/completions"))
            .filter_map(|l| l.split("] [").nth(1))
            .find(|s| s.len() == 8 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            break id.to_owned();
        }
        assert!(
            std::time::Instant::now() < deadline,
            "missing ordinary Chat access line"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    format!("/v0/management/request-log-by-id/{id}")
}

fn read_chat_observation(service: &Service) -> Response {
    let path = chat_observation_path(service);
    let host = format!("127.0.0.1:{}", service.port);
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        let log = management_http::request(
            service.port,
            "GET",
            &path,
            &host,
            &[("Authorization", "Bearer dummy-management-fixture")],
        );
        if log.status != 404 || std::time::Instant::now() >= deadline {
            return log;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

#[test]
fn plain_chat_attempt_can_finish_after_a_bodyless_second_hop() {
    let mock = Mock::start(vec![Reply::SeeOther, sse(Some(7))]);
    let service = serve(&format!("{ENABLED}{}", upstreams(&[up_a(&mock)])), 100);
    assert_done(&ask(&service, "fast", None, 73));
    service.wait_remaining(93);
    let seen = mock.seen();
    assert_eq!(seen.len(), 2);
    assert_eq!(upstream_body(&seen[0])["model"], "model-a");
    assert_eq!(seen[1].path, "/follow");
    assert!(seen[1].body.is_empty());
    assert_eq!(attempts(&service, 1).len(), 1);
    let rows = records(&service);
    let attempts = logical_attempts(&rows);
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0]["attempt"], 1);
    assert_eq!(attempts[0]["physical_sends"], "unknown");
}

#[test]
fn rewritten_chat_reports_selected_model_but_not_outbound_carrier() {
    const ADMIN: &str = "dummy-management-fixture";
    let mock = Mock::start(vec![sse(Some(7))]);
    let rules = "requests:\n  payload:\n    override:\n      - models: [{name: model-a, protocol: openai}]\n        params: {model: wire-only-model}\n";
    let service = serve(
        &format!(
            "management: {{secret-key: {ADMIN}}}\nobservability: {{logs: {{request-log: true}}}}\n{rules}{}",
            upstreams(&[up_a(&mock)])
        ),
        100,
    );
    assert_done(&ask(&service, "fast", None, 73));
    service.wait_remaining(93);
    let seen = mock.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(upstream_body(&seen[0])["model"], "wire-only-model");
    let records = records(&service);
    let attempts = logical_attempts(&records);
    assert_eq!(attempts.len(), 1);
    assert_eq!(
        attempts[0]["selected_model"],
        json!({"category":"catalogue","ordinal":1})
    );
    assert_eq!(attempts[0]["outbound_model"], "unavailable");
}

#[test]
fn enabled_chat_observation_is_readable_after_forwarding_and_settlement() {
    const ADMIN: &str = "dummy-management-fixture";
    let mock = Mock::start(vec![sse(Some(7))]);
    let service = serve(
        &format!(
            "management: {{secret-key: {ADMIN}}}\nobservability: {{logs: {{request-log: true}}}}\n{}",
            upstreams(&[up_a(&mock)])
        ),
        100,
    );
    let response = ask(&service, "fast", None, 73);
    assert_done(&response);
    assert_eq!(mock.seen().len(), 1);
    service.wait_remaining(93);
    let log = read_chat_observation(&service);
    assert_eq!(log.status, 200, "completed Chat observation: {}", log.body);
    let envelope: serde_json::Value = serde_json::from_str(log.body.lines().next().unwrap()).unwrap();
    assert_eq!(envelope["schema"], "obs1.v1");
    assert_eq!(envelope["route"], "/v1/chat/completions");
    let rows = parse_records(&log);
    let heads = rows.iter().filter(|r| r["kind"] == "head").collect::<Vec<_>>();
    assert_eq!(heads.len(), 2);
    assert_eq!(heads[0]["view"], "client_request");
    assert_eq!(heads[1]["framing"], "sse");
    assert!(rows.iter().any(|r| r["kind"] == "item" && r["role"] == "user"));
    assert!(rows.iter().any(|r| r["kind"] == "event" && r["class"] == "content"));
    assert_eq!(rows.iter().filter(|r| r["kind"] == "delivery").count(), 1);
    assert_eq!(rows.last().unwrap()["kind"], "delivery");
    let result = rows.iter().find(|r| r["kind"] == "attempt_result").unwrap();
    assert_eq!(result["outcome"], "completed");
    assert_eq!(result["charged"], 7);
    for forbidden in ["question 73", "Hel", CLIENT_KEY, KEY_A, ADMIN, "model-a", "fast"] {
        assert!(!log.body.contains(forbidden));
    }
}

const ENABLED: &str =
    "management: {secret-key: dummy-management-fixture}\nobservability: {logs: {request-log: true}}\n";
fn parse_records(log: &Response) -> Vec<serde_json::Value> {
    assert_eq!(log.status, 200);
    log.body.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}
fn records(service: &Service) -> Vec<serde_json::Value> {
    parse_records(&read_chat_observation(service))
}
fn logical_attempts(rows: &[serde_json::Value]) -> Vec<&serde_json::Value> {
    rows.iter().filter(|r| r["kind"] == "gateway_attempt").collect()
}
#[test]
fn gateway_retry_has_two_ordered_dispatches_and_one_charge() {
    let (a, b) = (
        Mock::start(vec![Reply::Json(429, SLOW_DOWN.into())]),
        Mock::start(vec![sse(Some(7))]),
    );
    let service = serve(&format!("{ENABLED}{}", two(ORDER, &a, &b)), 100);
    assert_done(&ask(&service, "fast", None, 73));
    service.wait_remaining(93);
    assert_eq!(a.seen().len(), 1);
    assert_eq!(b.seen().len(), 1);
    let rows = records(&service);
    let attempts = logical_attempts(&rows);
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0]["attempt"], 1);
    assert_eq!(attempts[1]["attempt"], 2);
    assert_ne!(attempts[0]["selected_target"], attempts[1]["selected_target"]);
    for attempt in attempts {
        assert_eq!(attempt["physical_sends"], "unknown");
        assert_eq!(attempt["outbound_model"], "unavailable");
    }
    let results = rows
        .iter()
        .filter(|r| r["kind"] == "attempt_result")
        .collect::<Vec<_>>();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["outcome"], "failed");
    assert_eq!(results[1]["charged"], 7);
}
#[test]
fn default_off_chat_forwards_without_observation() {
    let mock = Mock::start(vec![sse(Some(7))]);
    let service = serve(
        &format!(
            "management: {{secret-key: dummy-management-fixture}}\n{}",
            upstreams(&[up_a(&mock)])
        ),
        100,
    );
    assert_done(&ask(&service, "fast", None, 73));
    service.wait_remaining(93);
    assert_eq!(mock.seen().len(), 1);
    assert_eq!(read_chat_observation(&service).status, 404);
}

#[test]
#[ignore = "requires the isolated, dedicated /data/observations fixture"]
fn committed_chat_survives_clean_process_restart() {
    let mock = Mock::start(vec![sse(Some(7))]);
    assert_eq!(
        std::env::temp_dir(),
        std::path::Path::new("/fixtures"),
        "dedicated mount namespace required"
    );
    let mut service = serve(&format!("{ENABLED}{}", upstreams(&[up_a(&mock)])), 100);
    let get = |service: &Service, path: &str| {
        management_http::request(
            service.port,
            "GET",
            path,
            &format!("127.0.0.1:{}", service.port),
            &[("Authorization", "Bearer dummy-management-fixture")],
        )
    };
    assert_done(&ask(&service, "fast", None, 73));
    service.wait_remaining(93);
    let path = chat_observation_path(&service);
    let committed = read_chat_observation(&service);
    assert_eq!(committed.status, 200);
    // The normal access line exposes only the suffix. Obtain the full test argument
    // from this fixture's own member after clean stop, not from a new public surface.
    let envelope: serde_json::Value = serde_json::from_str(committed.body.lines().next().unwrap()).unwrap();
    let capture = envelope["capture_id"].as_str().unwrap();
    let first_pid = service.child.as_ref().unwrap().id();
    assert!(service.terminate().success());
    let names = std::fs::read_dir("/data/observations/committed")
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(names.len(), 1);
    let parts = names[0].split('.').collect::<Vec<_>>();
    assert_eq!(parts.len(), 3);
    assert!(parts[1] == capture);
    let correlation = parts[2];
    assert_eq!(correlation.len(), 36);
    assert!(path.ends_with(&correlation[28..]));
    let full = format!("/v0/management/request-log-by-id/{correlation}");
    service.start();
    assert_ne!(service.child.as_ref().unwrap().id(), first_pid);
    let restored = get(&service, &path);
    assert_eq!(
        restored.status, 200,
        "fresh authorized lookup after clean process restart"
    );
    assert!(restored.body == committed.body);
    let exact = get(&service, &full);
    assert_eq!(exact.status, 200);
    assert!(exact.body == committed.body);
    assert_eq!(mock.seen().len(), 1);
    service.wait_remaining(93);
}

#[test]
fn upstream_rejection_before_chat_output_has_a_settled_attempt_failure() {
    let mock = Mock::start(vec![Reply::Json(429, SLOW_DOWN.into())]);
    let service = serve(&format!("{ENABLED}{}", upstreams(&[up_a(&mock)])), 100);
    let before = service.quota();
    let response = ask(&service, "fast", None, 73);
    let rows = records(&service);
    let after = service.quota();
    let attempt = logical_attempts(&rows);
    assert_eq!(attempt.len(), 1);
    let result = rows.iter().find(|r| r["kind"] == "attempt_result").unwrap();
    assert_eq!(result["attempt"], attempt[0]["attempt"]);
    assert_eq!(response.status, 429);
    assert_eq!(mock.seen().len(), 1);
    assert_eq!(before["records"]["demo"], json!({"remaining":100}));
    assert_eq!(after, before);
    assert_eq!(result["outcome"], "failed");
    assert!(result["reported_total"].is_null() && result["charged"].is_null());
    assert_eq!(result["live_revision"], result["saved_revision"]);
    assert_eq!(rows.last().unwrap()["kind"], "delivery");
    assert_eq!(
        result["failure"],
        json!({"origin":"provider", "phase":"before_output", "terminal":"rejected", "status":429})
    );
}
