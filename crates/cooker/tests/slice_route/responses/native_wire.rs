//! Real public HTTP discovery over a loopback upstream and durable quota.
use super::*;

#[test]
fn native_wire_requests_storage_only_for_allowed_retained_http_turns() {
    let mut mismatches = Vec::new();
    for (case, policy, entry_opt_out, request, expected_store, retained) in [
        ("default", "", false, FIRST, Some(true), true),
        (
            "null",
            "responses: {native-continuation-exclude: null}\n",
            false,
            FIRST,
            Some(true),
            true,
        ),
        (
            "empty",
            "responses: {native-continuation-exclude: []}\n",
            false,
            FIRST,
            Some(true),
            true,
        ),
        (
            "global",
            "responses: {native-continuation-exclude: ['*']}\n",
            false,
            FIRST,
            None,
            true,
        ),
        (
            "provider",
            "responses: {native-continuation-exclude: [UP-A]}\n",
            false,
            FIRST,
            None,
            true,
        ),
        (
            "upstream model",
            "responses: {native-continuation-exclude: [MODEL-A]}\n",
            false,
            FIRST,
            None,
            true,
        ),
        (
            "target pattern",
            "responses: {native-continuation-exclude: ['up-a/model-*']}\n",
            false,
            FIRST,
            None,
            true,
        ),
        ("entry", "", true, FIRST, None, true),
        (
            "client veto",
            "",
            false,
            r#"{"model":"fast","input":"first","store":false}"#,
            Some(false),
            false,
        ),
    ] {
        let mock = Mock::start(vec![Reply::Json(200, NATIVE.into())]);
        let extra: &[(&str, &str)] = if entry_opt_out {
            &[("native-continuation", "false")]
        } else {
            &[]
        };
        let mut service = start_with_responses(
            &upstreams(&[entry("up-a", &mock, &[KEY_A], &[("model-a", Some("fast"))], extra)]),
            policy,
        );
        let reply = post(&service, request);
        assert_eq!(reply.status, 200, "{case}: {}", reply.body);
        let seen = mock.seen();
        assert_eq!(seen.len(), 1, "{case}: {seen:?}");
        assert_eq!(seen[0].path, RESPONSES_PATH, "{case}");
        let sent = upstream_body(&seen[0]);
        let actual_store = sent.get("store").cloned();
        if actual_store != expected_store.map(Value::Bool) {
            mismatches.push((case, actual_store, expected_store));
        }
        assert!(sent.get("previous_response_id").is_none(), "{case}");
        let id = reply.json()["id"].as_str().unwrap().to_owned();
        assert!(!reply.body.contains("resp_upstream_private"), "{case}");
        assert_eq!(
            resource(&service, "GET", &id, CLIENT_KEY).status,
            if retained { 200 } else { 404 },
            "{case}"
        );
        assert!(service.terminate().success(), "{case}");
        assert_eq!(service.remaining(), 95, "{case}");
    }
    assert!(mismatches.is_empty(), "wrong wire storage policy: {mismatches:?}");
}

fn stored_native_fixture() -> Value {
    let mut stored: Value = serde_json::from_str(NATIVE).unwrap();
    stored["store"] = true.into();
    stored
}

#[test]
fn native_reference_is_scoped_and_precommit_rejection_repairs_once() {
    const UPSTREAM_ID: &str = "resp_upstream_private";
    for repair in [false, true] {
        let first = stored_native_fixture();
        let mut second = first.clone();
        second["id"] = "resp_next_private".into();
        second["previous_response_id"] = UPSTREAM_ID.into();
        let mut script = vec![Reply::Json(200, first.to_string())];
        if repair {
            script.push(Reply::Json(
                400,
                r#"{"error":{"type":"invalid_request_error","code":"previous_response_not_found","param":"previous_response_id","message":"Previous response not found"}}"#.into(),
            ));
            script.push(Reply::Json(200, NATIVE.into()));
        } else {
            script.push(Reply::Json(200, second.to_string()));
        }
        let mock = Mock::start(script);
        let mut service = start_with_responses(&upstreams(&[up_a(&mock)]), "");
        let initial = post(&service, FIRST);
        assert_eq!(initial.status, 200, "{}", initial.body);
        assert!(!initial.body.contains(UPSTREAM_ID));
        let local_id = initial.json()["id"].as_str().unwrap().to_owned();
        let follow = serde_json::json!({"model":"fast","input":"second","previous_response_id":local_id}).to_string();
        let foreign = http::post_to(service.port, RESPONSES_PATH, Some(UNINITIALIZED_KEY), &[], &follow);
        assert_eq!(foreign.status, 400, "{}", foreign.body);
        assert_eq!(foreign.json()["error"]["code"], "previous_response_not_found");
        assert_eq!(mock.seen().len(), 1, "a foreign history reference must not dispatch");
        let next = post(&service, &follow);
        let seen = mock.seen();
        assert_eq!(
            upstream_body(&seen[1])["previous_response_id"],
            UPSTREAM_ID,
            "repair={repair}"
        );
        assert_eq!(next.status, 200, "repair={repair}: {}", next.body);
        assert_eq!(seen.len(), if repair { 3 } else { 2 });
        assert!(
            seen.iter()
                .all(|send| send.path == RESPONSES_PATH && send.auth.as_ref() == seen[0].auth.as_ref())
        );
        assert_eq!(upstream_body(&seen[0])["store"], true);
        assert!(!upstream_body(&seen[1])["input"].to_string().contains("first"));
        assert!(upstream_body(&seen[1])["input"].to_string().contains("second"));
        if repair {
            let full = upstream_body(&seen[2]);
            assert!(full.get("previous_response_id").is_none());
            assert!(full.get("store").is_none());
            let input = full["input"].to_string();
            assert!(["first", "answer", "second"].iter().all(|text| input.contains(text)));
        }
        assert!(!next.body.contains(UPSTREAM_ID) && !next.body.contains("resp_next_private"));
        assert_ne!(next.json()["id"], local_id);
        assert!(service.terminate().success());
        assert_eq!(service.remaining(), 90);
    }
}

#[test]
fn native_reference_bad_echo_discards_only_reported_work_and_disables_the_target() {
    check_failed_confirmation(false);
}

#[test]
fn only_one_overlapping_turn_sends_a_native_reference_to_the_same_target() {
    check_failed_confirmation(true);
}

fn check_failed_confirmation(overlap: bool) {
    let mut stored_a = stored_native_fixture();
    stored_a["id"] = "resp_prior_a_private".into();
    let mut stored_b = stored_a.clone();
    stored_b["id"] = "resp_prior_b_private".into();
    let mut discarded = stored_native_fixture();
    discarded["id"] = "resp_discard_private".into();
    discarded["output"][0]["content"][0]["text"] = "discarded generation".into();
    let mock = Mock::start(vec![
        Reply::Json(200, stored_a.to_string()),
        Reply::Json(200, stored_b.to_string()),
        if overlap {
            Reply::HeldJson(200, discarded.to_string())
        } else {
            Reply::Json(200, discarded.to_string())
        },
        Reply::Json(200, NATIVE.into()),
        Reply::Json(200, NATIVE.into()),
        Reply::Json(200, NATIVE.into()),
    ]);
    let mut service = start_with_responses(&upstreams(&[up_a(&mock)]), "");
    let first = post(&service, FIRST);
    let second = post(&service, r#"{"model":"fast","input":"other branch"}"#);
    assert_eq!((first.status, second.status), (200, 200));
    let follow = |reply: &Response| {
        serde_json::json!({"model":"fast","input":"next","previous_response_id":reply.json()["id"]}).to_string()
    };
    let first_follow = follow(&first);
    let second_follow = follow(&second);
    let (repaired, other) = if overlap {
        thread::scope(|scope| {
            let pending = scope.spawn(|| post(&service, &first_follow));
            let deadline = Instant::now() + WAIT;
            while mock.seen().len() < 3 {
                assert!(Instant::now() < deadline, "first confirmation did not send");
                thread::sleep(Duration::from_millis(5));
            }
            let other = post(&service, &second_follow);
            mock.release();
            (pending.join().unwrap(), other)
        })
    } else {
        let repaired = post(&service, &first_follow);
        assert_eq!(mock.seen().len(), 4, "one discarded attempt plus one repair");
        let other = post(&service, &second_follow);
        (repaired, other)
    };
    assert_eq!(repaired.status, 200, "{}", repaired.body);
    assert!(!repaired.body.contains("discarded generation"));
    let sends = mock.seen();
    assert_eq!(upstream_body(&sends[2])["previous_response_id"], "resp_prior_a_private");
    let (repair, safe) = if overlap { (4, 3) } else { (3, 4) };
    let repair = upstream_body(&sends[repair]);
    assert!(repair.get("previous_response_id").is_none() && repair.get("store").is_none());
    let safe = upstream_body(&sends[safe]);
    assert!(
        safe.get("previous_response_id").is_none(),
        "another branch reused a reference during or after failed confirmation"
    );
    assert!(
        safe.get("store").is_none(),
        "unconfirmed or ignored targets no longer request storage"
    );
    assert!(safe["input"].to_string().contains("other branch"));
    assert_eq!(other.status, 200, "{}", other.body);
    assert_eq!(sends.len(), 5);
    assert!(service.terminate().success());
    assert_eq!(
        service.remaining(),
        75,
        "reported discarded usage is charged once; no second discard"
    );
}

#[test]
fn native_wire_sends_full_history_and_publishes_only_local_response_id() {
    let mock = Mock::start(vec![Reply::Json(200, NATIVE.into()), Reply::Json(200, NATIVE.into())]);
    let forced = up_a(&mock).replace(
        "          alias: fast\n",
        "          alias: fast\n          force-mapping: true\n",
    );
    let service = start_with(&upstreams(&[forced]));
    let first = post(&service, r#"{"model":"fast","input":"first","store":true}"#);
    assert_eq!(mock.seen()[0].path, RESPONSES_PATH);
    assert!(upstream_body(&mock.seen()[0]).get("store").is_none());
    assert_eq!(first.status, 200, "{}", first.body);
    assert_eq!(first.json()["model"], "fast");
    let id = first.json()["id"].as_str().unwrap().to_owned();
    assert!(!first.body.contains("resp_upstream_private"));
    let second = post(
        &service,
        &serde_json::json!({"model":"fast","input":"second","previous_response_id":id,
            "store":false,"max_output_tokens":40,"temperature":0.5})
        .to_string(),
    );
    assert_eq!(second.status, 200, "{}", second.body);
    assert_eq!(second.json()["usage"]["total_tokens"], 5);
    let seen = mock.seen();
    assert_eq!(seen.len(), 2);
    assert!(seen.iter().all(|call| call.path == RESPONSES_PATH));
    assert!(
        seen.iter()
            .all(|call| call.auth.as_deref() == Some(&format!("Bearer {KEY_A}")))
    );
    let upload = upstream_body(&seen[1]);
    let input = upload["input"].to_string();
    for value in ["first", "answer", "second"] {
        assert!(input.contains(value), "missing {value} in {input}");
    }
    assert!(upload.get("previous_response_id").is_none(), "{upload}");
    assert_eq!(upload["store"], false);
    assert_eq!(upload["max_output_tokens"], 40);
    assert_eq!(upload["temperature"], 0.5);
    service.wait_remaining(90);
    let logs = attempts(&service, 2);
    assert_eq!(logs.len(), 2);
    assert!(logs.iter().all(|line| number(line, "charged") == 5));
}

#[test]
fn native_wire_endpoint_absence_switches_inside_one_attempt_and_remembers() {
    use serde_json::json;
    for code in [404, 405, 501] {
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
            "/admin/v1/export",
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
            "/admin/v1/apply",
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
fn streamed_native_missing_echo_is_repaired_before_any_client_event() {
    let Reply::Sse { mut events, .. } = native_sse() else {
        unreachable!()
    };
    events.truncate(4);
    let mut bad: Value = serde_json::from_str(&events[3]).unwrap();
    bad["delta"] = "must not reach the client".into();
    events[3] = bad.to_string();
    let mock = Mock::start(vec![
        Reply::Json(200, stored_native_fixture().to_string()),
        Reply::Sse {
            events,
            hold_before: None,
            truncate: false,
        },
        native_sse(),
    ]);
    let mut service = start_with_responses(&upstreams(&[up_a(&mock)]), "");
    let first = post(&service, FIRST);
    assert_eq!(first.status, 200, "{}", first.body);
    let request = serde_json::json!({"model":"fast","input":"streamed next","stream":true,
        "previous_response_id":first.json()["id"]})
    .to_string();
    let reply = post(&service, &request);
    let sends = mock.seen();
    let delta = upstream_body(&sends[1]);
    assert_eq!(
        delta["previous_response_id"], "resp_upstream_private",
        "streamed native reference was not sent"
    );
    assert_eq!(sends.len(), 3, "one native send plus one repair after the initial turn");
    let repair = upstream_body(&sends[2]);
    assert!(repair.get("previous_response_id").is_none() && repair.get("store").is_none());
    assert!(
        ["first", "answer", "streamed next"]
            .iter()
            .all(|s| repair["input"].to_string().contains(s))
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert!(!reply.body.contains("must not reach the client"));
    assert!(!reply.body.contains("resp_upstream_private"));
    for event in ["response.created", "response.completed"] {
        assert_eq!(
            reply
                .body
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line.strip_prefix("data: ")?).ok())
                .filter(|frame| frame["type"] == event)
                .count(),
            1,
            "{}",
            reply.body
        );
    }
    assert!(service.terminate().success());
    assert_eq!(
        service.remaining(),
        88,
        "unreported discarded streaming attempt costs zero"
    );
}

#[test]
fn streamed_retention_acquires_a_binding_and_matching_opening_echo_commits() {
    const ID: &str = "resp_upstream_private";
    let mut stored = native_sse();
    if let Reply::Sse { events, .. } = &mut stored {
        let mut terminal: Value = serde_json::from_str(events.last().unwrap()).unwrap();
        terminal["response"]["store"] = true.into();
        *events.last_mut().unwrap() = terminal.to_string();
    }
    let mut continued = native_sse();
    if let Reply::Sse { events, .. } = &mut continued {
        let mut opening: Value = serde_json::from_str(&events[0]).unwrap();
        opening["response"]["previous_response_id"] = ID.into();
        events[0] = opening.to_string();
    }
    let mock = Mock::start(vec![stored, continued]);
    let mut service = start_with_responses(&upstreams(&[up_a(&mock)]), "");
    let first = post(&service, r#"{"model":"fast","input":"first","stream":true}"#);
    assert_eq!(first.status, 200, "{}", first.body);
    let local = first
        .body
        .lines()
        .find_map(|line| {
            let value: Value = serde_json::from_str(line.strip_prefix("data: ")?).ok()?;
            (value["type"] == "response.completed").then_some(value["response"]["id"].as_str()?.to_owned())
        })
        .expect(&first.body);
    let next = post(
        &service,
        &serde_json::json!({"model":"fast","input":"next","stream":true,"previous_response_id":local}).to_string(),
    );
    assert_eq!(next.status, 200, "{}", next.body);
    assert!(
        !next.body.contains(ID),
        "private reference or response ID in {}",
        next.body
    );
    assert_eq!(next.body.matches("event: response.completed").count(), 1);
    let sends = mock.seen();
    assert_eq!(sends.len(), 2);
    assert_eq!(upstream_body(&sends[0])["store"], true);
    let delta = upstream_body(&sends[1]);
    assert_eq!(delta["previous_response_id"], ID);
    assert!(!delta["input"].to_string().contains("first"));
    assert!(service.terminate().success());
    assert_eq!(service.remaining(), 86);
}

#[test]
fn xai_native_http_retains_and_confirms_a_reference_without_http_opt_out() {
    const ID: &str = "resp_upstream_private";
    const DISCARDED: &str = "xai discarded attempt text";
    let events = |stored: bool, confirm: bool, discard: bool| {
        let Reply::Sse { mut events, .. } = native_sse() else {
            unreachable!()
        };
        for event in &mut events {
            let mut value: Value = serde_json::from_str(event).unwrap();
            if let Some(response) = value.get_mut("response") {
                response["model"] = "grok-4".into();
            }
            if confirm && value["type"] == "response.created" {
                value["response"]["previous_response_id"] = ID.into();
            }
            if stored && value["type"] == "response.completed" {
                value["response"]["store"] = true.into();
            }
            if discard && value["type"] == "response.output_text.delta" {
                value["delta"] = DISCARDED.into();
            }
            *event = value.to_string();
        }
        if discard {
            // No terminal usage for the rejected reference attempt.
            events.pop();
        }
        Reply::Sse {
            events,
            hold_before: None,
            truncate: false,
        }
    };
    for (excluded, entry_opt_out, next_auth, missing_echo) in [
        (false, false, "Bearer mock-a", false),
        (false, false, "Bearer mock-a", true),
        (false, false, "Bearer mock-b", false),
        (true, false, "Bearer mock-a", false),
        (false, true, "Bearer mock-a", false),
    ] {
        let enabled = !excluded && !entry_opt_out;
        let reference = enabled && next_auth == "Bearer mock-a";
        let mut replies = vec![
            events(enabled, false, false),
            events(false, reference && !missing_echo, missing_echo),
        ];
        if missing_echo {
            replies.push(events(false, false, false));
        }
        let mock = Mock::start(replies);
        let entry_policy = if entry_opt_out {
            "      native-continuation: false\n"
        } else {
            ""
        };
        let upstream = format!(
            "api-keys:\n  xai:\n    - base-url: {}\n{entry_policy}      keys: [{{api-key: sk-fixture-xai, headers: {{Authorization: '$X-Upstream-Authorization'}}}}]\n      models: [{{name: grok-4, alias: fast}}]\n",
            mock.base_url()
        );
        let policy = if excluded {
            "responses: {native-continuation-exclude: [xai]}\n"
        } else {
            ""
        };
        let mut service = start_with_responses(&upstream, policy);
        let send = |auth, body: &str| {
            http::post_to(
                service.port,
                RESPONSES_PATH,
                Some(CLIENT_KEY),
                &[("X-Upstream-Authorization", auth)],
                body,
            )
        };
        let first = send(
            "Bearer mock-a",
            r#"{"model":"fast","input":"first xai turn","stream":true}"#,
        );
        assert_eq!(first.status, 200, "{}", first.body);
        let local = first
            .body
            .lines()
            .find_map(|line| {
                let value: Value = serde_json::from_str(line.strip_prefix("data: ")?).ok()?;
                (value["type"] == "response.completed").then_some(value["response"]["id"].as_str()?.to_owned())
            })
            .expect(&first.body);
        let next = send(
            next_auth,
            &serde_json::json!({"model":"fast","input":"second xai turn","stream":true,"previous_response_id":local})
                .to_string(),
        );
        assert_eq!(next.status, 200, "{}", next.body);
        let sends = mock.seen();
        assert_eq!(sends.len(), 2 + usize::from(missing_echo));
        assert!(sends.iter().all(|send| send.path == RESPONSES_PATH));
        assert_eq!(sends[0].auth.as_deref(), Some("Bearer mock-a"));
        assert!(sends[1..].iter().all(|send| send.auth.as_deref() == Some(next_auth)));
        let full = upstream_body(&sends[0]);
        let delta = upstream_body(&sends[1]);
        assert_eq!(full["store"], enabled, "xAI HTTP storage policy");
        assert_eq!(delta["store"], enabled);
        if reference {
            assert_eq!(delta["previous_response_id"], ID, "full: {full}\nfollow-up: {delta}");
            assert!(!delta["input"].to_string().contains("first xai turn"));
        } else {
            assert!(delta.get("previous_response_id").is_none());
            assert!(delta["input"].to_string().contains("first xai turn"));
        }
        assert!(delta["input"].to_string().contains("second xai turn"));
        if missing_echo {
            let repair = upstream_body(&sends[2]);
            assert_eq!(repair["store"], false);
            assert!(repair.get("previous_response_id").is_none());
            for text in ["first xai turn", "answer", "second xai turn"] {
                assert!(repair["input"].to_string().contains(text));
            }
        }
        assert_eq!(next.body.matches("event: response.created").count(), 1);
        assert_eq!(next.body.matches("event: response.completed").count(), 1);
        assert!(!next.body.contains(DISCARDED));
        assert!(!first.body.contains(ID) && !next.body.contains(ID));
        assert!(service.terminate().success());
        assert_eq!(service.remaining(), 86);
    }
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
        events,
        hold_before: None,
        truncate: false,
    }]);
    let service = start_with(&upstreams(&[
        up_a(&a),
        entry("up-b", &b, &[KEY_B], &[("model-b", Some("slow"))], &[]),
    ]));
    let read = |model, terminal| {
        let reply = post(
            &service,
            &serde_json::json!({"model":model,"input":"stream","stream":true}).to_string(),
        );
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
