//! A native wire the endpoint lacks: fallback, what is learned and settlement.

use super::*;

fn check_endpoint_absence(code: u16) {
    use serde_json::json;
    let mock = Mock::start(vec![
        Reply::Json(code, r#"{"error":{"message":"endpoint unavailable"}}"#.into()),
        Reply::Json(200, CHAT.into()),
        Reply::Json(200, CHAT.into()),
        Reply::Json(200, CHAT.into()),
    ]);
    let service = start_with(&format!(
        "routing: {{retry: {{max-retry-credentials: 1}}}}\n{}",
        upstreams(&[up_a(&mock)])
    ));
    let first = post(&service, FIRST);
    assert_eq!(first.status, 200, "{code}: {}", first.body);
    assert_eq!(first.json()["usage"]["total_tokens"], 5);
    let id = first.json()["id"].as_str().unwrap().to_owned();
    let second = post(
        &service,
        &json!({"model":"fast","input":"second","previous_response_id":id}).to_string(),
    );
    assert_eq!(second.status, 200, "{code}: {}", second.body);
    assert_eq!(second.json()["usage"]["total_tokens"], 5);
    let chat = http::post_to(
        service.port,
        CHAT_PATH,
        Some(CLIENT_KEY),
        &[],
        r#"{"model":"fast","messages":[{"role":"user","content":"ordinary"}]}"#,
    );
    assert_eq!(chat.status, 200, "{code}: {}", chat.body);
    let seen = mock.seen();
    assert_eq!(
        seen.iter().map(|call| call.path.as_str()).collect::<Vec<_>>(),
        [RESPONSES_PATH, CHAT_PATH, CHAT_PATH, CHAT_PATH],
        "{code}"
    );
    let history = upstream_body(&seen[2]);
    let messages = history["messages"].to_string();
    for value in ["first", "answer", "second"] {
        assert!(messages.contains(value), "{code}: missing {value} in {messages}");
    }
    assert!(!seen[2].body.contains(&id));
    assert!(!seen[2].body.contains("upstream-private"));
    service.wait_remaining(85);
    let logs = attempts(&service, 3);
    assert_eq!(logs.len(), 3, "{code}: {logs:?}");
    assert!(logs.iter().all(|line| number(line, "charged") == 5), "{code}: {logs:?}");
}

#[test]
fn native_wire_endpoint_absence_404_switches_inside_one_attempt_and_remembers() {
    check_endpoint_absence(404);
}

#[test]
fn native_wire_endpoint_absence_405_switches_inside_one_attempt_and_remembers() {
    check_endpoint_absence(405);
}

#[test]
fn native_wire_endpoint_absence_501_switches_inside_one_attempt_and_remembers() {
    check_endpoint_absence(501);
}

#[test]
fn native_wire_does_not_downgrade_on_other_failures_or_after_success_headers() {
    for (code, body) in [
        (400, r#"{"error":{"message":"invalid request"}}"#),
        (429, r#"{"error":{"message":"rate limited"}}"#),
        (500, r#"{"error":{"message":"server fault"}}"#),
        (404, r#"{"error":{"code":"model_not_found","message":"missing model"}}"#),
        (404, r#"{"error":{"message":"no such model"}}"#),
        (
            404,
            r#"{"error":{"param":"previous_response_id","message":"invalid value"}}"#,
        ),
        (
            404,
            r#"{"error":{"code":"previous_response_not_found","message":"missing response"}}"#,
        ),
        (
            501,
            r#"{"error":{"message":"late refusal"},"output":[{"id":"already-executed"}]}"#,
        ),
        (200, "not json"),
    ] {
        let mock = Mock::start(vec![Reply::Json(code, body.into()), Reply::Json(200, CHAT.into())]);
        let service = start(&mock);
        let reply = post(&service, FIRST);
        assert!(reply.status >= 400, "{code}: {}", reply.body);
        let seen = mock.seen();
        assert_eq!(seen.len(), 1, "{code}/{body}: {}", service.log());
        assert_eq!(seen[0].path, RESPONSES_PATH);
        let logs = attempts(&service, 1);
        assert_eq!(logs.len(), 1, "{code}: {logs:?}");
        assert_eq!(service.remaining(), 100, "{code}");
    }
}

#[test]
fn native_wire_learning_does_not_cross_accounts_endpoints_or_models() {
    let first = Mock::start(vec![
        Reply::Json(404, "not found".into()),
        Reply::Json(200, CHAT.into()),
        Reply::Json(200, NATIVE.into()),
        Reply::Json(200, NATIVE.into()),
        Reply::Json(200, CHAT.into()),
    ]);
    let second = Mock::start(vec![Reply::Json(200, NATIVE.into())]);
    let service = start_with(&upstreams(&[
        entry(
            "up-a",
            &first,
            &[KEY_A],
            &[("model-a", Some("fast")), ("glm-4.7", Some("same-account-other-model"))],
            &[],
        ),
        entry(
            "same-endpoint-other-account",
            &first,
            &[KEY_B],
            &[("model-a", Some("other-account"))],
            &[],
        ),
        entry(
            "other-endpoint",
            &second,
            &[KEY_A],
            &[("model-a", Some("other-endpoint"))],
            &[],
        ),
    ]));
    for model in [
        "fast",
        "same-account-other-model",
        "other-account",
        "other-endpoint",
        "fast",
    ] {
        let reply = post(&service, &serde_json::json!({"model":model,"input":"ask"}).to_string());
        assert_eq!(reply.status, 200, "{model}: {}", reply.body);
    }
    let seen = first.seen();
    assert_eq!(
        seen.iter().map(|call| call.path.as_str()).collect::<Vec<_>>(),
        [RESPONSES_PATH, CHAT_PATH, RESPONSES_PATH, RESPONSES_PATH, CHAT_PATH]
    );
    assert_eq!(upstream_body(&seen[2])["model"], "glm-4.7");
    assert_eq!(seen[3].auth.as_deref(), Some(format!("Bearer {KEY_B}").as_str()));
    let separate = second.seen();
    assert_eq!(separate.len(), 1);
    assert_eq!(separate[0].path, RESPONSES_PATH);
    service.wait_remaining(75);
}

#[test]
fn native_wire_learning_uses_effective_authorization() {
    let mock = Mock::start(vec![
        Reply::Json(405, "method not allowed".into()),
        Reply::Json(200, CHAT.into()),
        Reply::Json(200, NATIVE.into()),
        Reply::Json(200, CHAT.into()),
    ]);
    let service = start_with(&upstreams(&[entry(
        "up-a",
        &mock,
        &[KEY_A],
        &[("model-a", Some("fast"))],
        &[("headers", "{Authorization: '$X-Upstream-Authorization'}")],
    )]));
    for auth in ["Bearer mock-a", "Bearer mock-b", "Bearer mock-a"] {
        let reply = http::post_to(
            service.port,
            RESPONSES_PATH,
            Some(CLIENT_KEY),
            &[("X-Upstream-Authorization", auth)],
            FIRST,
        );
        assert_eq!(reply.status, 200, "{auth}: {}", reply.body);
    }
    let seen = mock.seen();
    assert_eq!(
        seen.iter()
            .map(|call| (call.path.as_str(), call.auth.as_deref()))
            .collect::<Vec<_>>(),
        [
            (RESPONSES_PATH, Some("Bearer mock-a")),
            (CHAT_PATH, Some("Bearer mock-a")),
            (RESPONSES_PATH, Some("Bearer mock-b")),
            (CHAT_PATH, Some("Bearer mock-a")),
        ]
    );
    service.wait_remaining(85);
}

#[test]
fn native_wire_refuses_a_second_send_after_live_credential_rotation() {
    let mock = Mock::start(vec![
        Reply::HeldJson(404, "not found".into()),
        Reply::Json(200, NATIVE.into()),
    ]);
    let service = start_with(&format!(
        "routing: {{retry: {{max-retry-credentials: 1}}}}\n{}",
        upstreams(&[up_a(&mock)])
    ));
    thread::scope(|scope| {
        let pending = scope.spawn(|| post(&service, FIRST));
        let deadline = Instant::now() + WAIT;
        while mock.seen().is_empty() {
            assert!(Instant::now() < deadline, "no initial dispatch");
            thread::sleep(Duration::from_millis(5));
        }
        let exported = request_with_header(
            &service,
            "GET",
            "/admin/v0/config/export",
            "Authorization",
            &format!("Bearer {MANAGEMENT_KEY}"),
        );
        assert_eq!(exported.status, 200, "{}", exported.body);
        let etag = header(&exported.head, "ETag").unwrap();
        let apply = serde_json::json!({"ops":[{"op":"put","kind":"provider","id":"up-a","spec":{
            "type":"openai-compatibility", "base-url":mock.base_url(), "keys":[{"api-key":KEY_B}],
            "models":[{"name":"model-a","alias":"fast"}]
        }}]});
        let applied = http::post_to(
            service.port,
            "/admin/v0/config/apply",
            Some(MANAGEMENT_KEY),
            &[("If-Match", &etag)],
            &apply.to_string(),
        );
        mock.release();
        assert_eq!(applied.status, 200, "{}", applied.body);
        let reply = pending.join().unwrap();
        assert_eq!(reply.status, 404, "{}", reply.body);
    });
    let seen = mock.seen();
    assert_eq!(seen.len(), 1, "revoked account was sent again: {seen:?}");
    assert_eq!(seen[0].path, RESPONSES_PATH);
    assert_eq!(seen[0].auth.as_deref(), Some(format!("Bearer {KEY_A}").as_str()));
    let reply = post(&service, FIRST);
    assert_eq!(reply.status, 200, "{}", reply.body);
    let seen = mock.seen();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1].path, RESPONSES_PATH);
    assert_eq!(seen[1].auth.as_deref(), Some(format!("Bearer {KEY_B}").as_str()));
    service.wait_remaining(95);
}

#[test]
fn native_wire_remembers_the_actual_payload_model() {
    let mock = Mock::start(vec![
        Reply::Json(404, "not found".into()),
        Reply::Json(200, CHAT.into()),
        Reply::Json(200, NATIVE.into()),
        Reply::Json(200, CHAT.into()),
    ]);
    let rules = "requests:\n  payload:\n    override:\n      - models: [{name: model-a, protocol: openai-response, headers: {X-Route-Test: rewrite}}]\n        params: {model: wire-only-model, background: true, previous_response_id: resp_injected_never}\n";
    let service = start_with(&format!("{rules}{}", upstreams(&[up_a(&mock)])));
    for mode in ["rewrite", "original", "rewrite"] {
        let reply = http::post_to(
            service.port,
            RESPONSES_PATH,
            Some(CLIENT_KEY),
            &[("X-Route-Test", mode)],
            FIRST,
        );
        assert_eq!(reply.status, 200, "{mode}: {}", reply.body);
    }
    let seen = mock.seen();
    assert_eq!(
        seen.iter().map(|call| call.path.as_str()).collect::<Vec<_>>(),
        [RESPONSES_PATH, CHAT_PATH, RESPONSES_PATH, CHAT_PATH]
    );
    let native = upstream_body(&seen[0]);
    assert_eq!(native["model"], "wire-only-model");
    assert!(native.get("background").is_none(), "{native}");
    assert!(native.get("previous_response_id").is_none(), "{native}");
    assert_eq!(upstream_body(&seen[2])["model"], "model-a");
    service.wait_remaining(85);
}

#[test]
fn native_wire_an_incomplete_absence_answer_does_not_send_again() {
    let mock = Mock::start(vec![
        Reply::TruncatedJson(404, "not found".into()),
        Reply::Json(200, NATIVE.into()),
    ]);
    let service = start_with(&format!(
        "routing: {{cooldown: {{disable-cooling: true}}}}\n{}",
        upstreams(&[up_a(&mock)])
    ));
    let error = post(&service, FIRST);
    assert_eq!(error.status, 404, "{}", error.body);
    assert_eq!(mock.seen().len(), 1);
    let reply = post(&service, FIRST);
    assert_eq!(reply.status, 200, "{}", reply.body);
    let seen = mock.seen();
    assert_eq!(seen.len(), 2);
    assert!(seen.iter().all(|call| call.path == RESPONSES_PATH));
    service.wait_remaining(95);
}

#[test]
fn native_wire_streaming_fallback_and_native_failure_settle_once_each() {
    let Reply::Sse { mut events, .. } = native_sse() else {
        unreachable!()
    };
    let failure = serde_json::json!({"type":"response.failed","response":{
        "id":"resp_upstream_private","object":"response","created_at":1,"model":"model-a","status":"failed",
        "error":{"code":"server_error","message":"some error"},"usage":{"input_tokens":2,"output_tokens":3,"total_tokens":5}
    }});
    *events.last_mut().unwrap() = failure.to_string();
    let a = Mock::start(vec![Reply::Json(404, "not found".into()), sse(Some(7))]);
    let b = Mock::start(vec![Reply::Sse {
        hold_before: Some(events.len() - 1),
        events,
        truncate: false,
    }]);
    let service = start_with(&upstreams(&[
        up_a(&a),
        entry("up-b", &b, &[KEY_B], &[("model-b", Some("slow"))], &[]),
    ]));
    let read = |model, terminal| {
        let body = serde_json::json!({"model":model,"input":"stream","stream":true}).to_string();
        let reply = http::post_committed(service.port, RESPONSES_PATH, CLIENT_KEY, &body, || {
            if model == "slow" {
                b.release();
            }
        });
        assert_eq!(reply.status, 200, "{}", reply.body);
        let finals: Vec<Value> = reply
            .body
            .lines()
            .filter_map(|line| {
                let event: Value = serde_json::from_str(line.strip_prefix("data: ")?).ok()?;
                matches!(event["type"].as_str(), Some("response.completed" | "response.failed")).then_some(event)
            })
            .collect();
        assert_eq!(finals.len(), 1, "{}", reply.body);
        assert_eq!(finals[0]["type"], terminal);
        finals[0]["response"]["usage"]["total_tokens"].clone()
    };
    assert_eq!(read("fast", "response.completed"), 7);
    assert_eq!(read("slow", "response.failed"), 5);
    assert_eq!(
        a.seen().iter().map(|call| call.path.as_str()).collect::<Vec<_>>(),
        [RESPONSES_PATH, CHAT_PATH]
    );
    let seen = b.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, RESPONSES_PATH);
    service.wait_remaining(88);
    let logs = attempts(&service, 2);
    assert_eq!(logs.len(), 2);
    assert_eq!(logs.iter().map(|line| number(line, "charged")).sum::<u64>(), 12);
}
