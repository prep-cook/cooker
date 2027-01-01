//! Public Responses generation, compact and count operations on the listener.
use super::*;

#[test]
fn codex_http_responses_alias_preserves_exchange_and_usage_endpoint() {
    let mock = Mock::start(vec![
        Reply::Json(404, r#"{"error":{"message":"endpoint unavailable"}}"#.into()),
        Reply::Json(200, CHAT.into()),
        Reply::Json(200, CHAT.into()),
    ]);
    let mut service = start(&mock);
    for (path, input, balance) in [
        ("/backend-api/codex/responses", "codex fixture", 95),
        (RESPONSES_PATH, "ordinary fixture", 90),
    ] {
        let request = serde_json::json!({"model":"fast","input":input,"store":false});
        let reply = http::post_to(service.port, path, Some(CLIENT_KEY), &[], &request.to_string());
        assert_eq!(reply.status, 200, "{path}: {}", reply.body);
        let answer = reply.json();
        assert_eq!(answer["output"][0]["content"][0]["text"], "answer");
        assert_eq!(answer["usage"]["total_tokens"], 5);
        assert!(!reply.body.contains("upstream-private"));
        service.wait_remaining(balance);
        let usage = request_with_header(
            &service,
            "POST",
            "/admin/v0/usage/queue/drain?count=10",
            "Authorization",
            &format!("Bearer {MANAGEMENT_KEY}"),
        );
        assert_eq!(usage.status, 200, "{}", usage.body);
        let mut records: Value = serde_json::from_str(&usage.body).unwrap();
        let records: Vec<Value> = serde_json::from_value(records["records"].take()).unwrap();
        assert_eq!(records.len(), 1, "{path}: {records:?}");
        assert_eq!(records[0]["endpoint"], format!("POST {path}"));
        assert_eq!(records[0]["tokens"]["total_tokens"], 5);
        assert_eq!(records[0]["target"], "up-a/model-a");
        let seen = mock.seen();
        let chat = seen.last().unwrap();
        assert_eq!(chat.path, CHAT_PATH);
        let upload = upstream_body(chat);
        assert_eq!(upload["model"], "model-a");
        assert_eq!(upload["messages"][0]["role"], "user");
        assert_eq!(upload["messages"][0]["content"], input);
    }
    assert_eq!(
        mock.seen().iter().map(|send| send.path.as_str()).collect::<Vec<_>>(),
        [RESPONSES_PATH, CHAT_PATH, CHAT_PATH]
    );
    assert_eq!(service.remaining(), 90);
    assert!(service.terminate().success(), "{}", service.log());
}

const COMPACTION: &str = r#"{"id":"c","object":"response.compaction","created_at":4,"model":"model-a","output":[{"id":"i","type":"compaction","encrypted_content":"secret"}],"usage":{"input_tokens":3,"output_tokens":1,"total_tokens":4}}"#;

#[test]
fn responses_compact_native_wire_and_one_debit() {
    let mock = Mock::start(vec![Reply::Json(200, COMPACTION.into())]);
    let mut service = start(&mock);
    let reply = http::post_to(
        service.port,
        "/v1/responses/compact",
        Some(CLIENT_KEY),
        &[],
        r#"{"model":"fast","input":"hello","stream":false}"#,
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(header(&reply.head, "content-type").as_deref(), Some("application/json"));
    assert_eq!(header(&reply.head, "access-control-allow-origin").as_deref(), Some("*"));
    let value: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(value["object"], "response.compaction", "{}", reply.body);
    assert_eq!(value["usage"]["total_tokens"], 4);
    assert_eq!(value["output"][0]["encrypted_content"], "secret", "{}", reply.body);
    let id = value["id"].as_str().unwrap();
    assert!(id.starts_with("resp_"), "{id}");
    assert_eq!(value["store"], true);
    for field in ["instructions", "parallel_tool_calls", "tool_choice", "tools"] {
        assert!(!value.as_object().unwrap().contains_key(field), "{field}");
    }
    let lookup = resource(&service, "GET", id, CLIENT_KEY);
    assert_eq!(lookup.status, 200, "{}", lookup.body);
    let mut expected = value.clone();
    let fields = expected.as_object_mut().unwrap();
    fields.extend(
        serde_json::json!({"instructions": null, "parallel_tool_calls": true, "tool_choice": "auto", "tools": []})
            .as_object()
            .unwrap()
            .clone(),
    );
    assert_eq!(lookup.json(), expected);
    let seen = mock.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/v1/responses/compact");
    assert_eq!(
        seen[0].body,
        r#"{"input":[{"type":"message","role":"user","content":"hello"}],"model":"model-a"}"#
    );
    assert_eq!(service.remaining(), 96);
    assert!(service.terminate().success());
    let lines = attempts(&service, 1);
    assert_eq!(lines.len(), 1, "{lines:?}");
    let line = &lines[0];
    for (name, expected) in [
        ("target", "up-a/model-a"),
        ("selection", "fresh"),
        ("usage", "4"),
        ("charged", "4"),
    ] {
        assert_eq!(field(line, name).as_deref(), Some(expected), "{line}");
    }
}

#[test]
fn responses_compact_streaming_is_rejected_on_both_paths() {
    let mock = Mock::start(vec![]);
    let mut service = start(&mock);
    for path in ["/v1/responses/compact", "/backend-api/codex/responses/compact"] {
        let reply = http::post_to(
            service.port,
            path,
            Some(CLIENT_KEY),
            &[],
            r#"{"model":"fast","input":"hello","stream":true}"#,
        );
        assert_eq!(reply.status, 400, "{path}: {}", reply.body);
        let body: Value = serde_json::from_str(&reply.body).unwrap();
        assert_eq!(body["error"]["type"], "invalid_request_error");
        assert_eq!(
            body["error"]["message"],
            "Streaming not supported for compact responses"
        );
    }
    assert!(mock.seen().is_empty());
    assert_eq!(service.remaining(), 100);
    assert!(service.terminate().success());
}

#[test]
fn responses_compact_codex_alias_uses_the_subagent_marker() {
    let mock = Mock::start(vec![Reply::Json(200, COMPACTION.into())]);
    let mut service = start_with(&format!(
        "upstream: {{codex: {{orphan-delegation-compatibility: true}}}}\n{}",
        upstreams(&[up_a(&mock)]),
    ));
    let body = r#"{"model":"fast","input":[{"type":"function_call_output","call_id":"x","name":"create_thread","namespace":"codex_app","output":"task-result"}]}"#;
    let path = "/backend-api/codex/responses/compact";
    let unmarked = http::post_to(service.port, path, Some(CLIENT_KEY), &[], body);
    assert_eq!(unmarked.status, 400, "{}", unmarked.body);
    assert!(mock.seen().is_empty());
    let rewritten = http::post_to(
        service.port,
        path,
        Some(CLIENT_KEY),
        &[("x-openai-subagent", "collab_spawn")],
        body,
    );
    assert_eq!(rewritten.status, 200, "{}", rewritten.body);
    assert_eq!(rewritten.json()["object"], "response.compaction");
    let seen = mock.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/v1/responses/compact");
    let rewritten = upstream_body(&seen[0]);
    let item = &rewritten["input"][0];
    assert_eq!(item["type"], "message");
    assert_eq!(item["role"], "user");
    assert!(
        item.to_string().contains("Tool output from codex_app__create_thread"),
        "{item}"
    );
    assert!(item.to_string().contains("task-result"), "{item}");
    assert_eq!(service.remaining(), 96);
    assert!(service.terminate().success());
}

#[test]
fn responses_compact_classifies_availability_client_and_transient_faults() {
    for (status, expected, sends_a, sends_b, remaining) in [
        (404, 200, 2, 2, 92),
        (405, 200, 2, 2, 92),
        (501, 200, 2, 2, 92),
        (400, 400, 2, 0, 100),
        (409, 409, 2, 0, 100),
        (413, 413, 2, 0, 100),
        (422, 422, 2, 0, 100),
        (408, 200, 1, 2, 92),
        (500, 200, 1, 2, 92),
        (502, 200, 1, 2, 92),
        (503, 200, 1, 2, 92),
        (504, 200, 1, 2, 92),
        (402, 200, 1, 2, 92),
        (403, 200, 1, 2, 92),
        (429, 200, 1, 2, 92),
    ] {
        let first = Reply::Json(status, r#"{"error":{"message":"test fault"}}"#.into());
        let a = Mock::start(vec![first.clone(), first]);
        let b = Mock::start(vec![
            Reply::Json(200, COMPACTION.into()),
            Reply::Json(200, COMPACTION.into()),
        ]);
        let mut service = start_with(&format!(
            "routing: {{session-affinity: false, providers: {{order: [up-a, up-b]}}, cooldown: {{transient-error-cooldown-seconds: 60}}}}\n{}",
            upstreams(&[up_a(&a), up_b(&b)])
        ));
        for _ in 0..2 {
            let reply = http::post_to(service.port, "/v1/responses/compact", Some(CLIENT_KEY), &[], FIRST);
            assert_eq!(reply.status, expected, "upstream {status}: {}", reply.body);
        }
        assert_eq!(a.seen().len(), sends_a, "upstream {status}");
        assert_eq!(b.seen().len(), sends_b, "upstream {status}");
        assert_eq!(service.remaining(), remaining, "upstream {status}");
        assert!(service.terminate().success());
    }
}

#[test]
fn a_claude_relay_summarizes_and_still_reads_the_items_of_claude() {
    const CLAUDE: &str = "claude-sonnet-4-5-20250929";
    let mock = Mock::start(vec![
        Reply::Json(200, r#"{"id":"msg_c","type":"message","role":"assistant","model":"claude-sonnet-4-5-20250929","content":[{"type":"text","text":"A summary."}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":9,"output_tokens":3}}"#.into()),
        Reply::Sse {
            events: [
                r#"{"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-4-5-20250929","content":[],"usage":{"input_tokens":5,"output_tokens":0}}}"#,
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":"hi"}}"#,
                r#"{"type":"content_block_stop","index":0}"#,
                r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}"#,
                r#"{"type":"message_stop"}"#,
            ].map(str::to_owned).to_vec(),
            hold_before: None,
            truncate: false,
        },
    ]);
    let mut service = start_with(&format!(
        "model-catalog: [{{match: {CLAUDE}, overrides: {{default-max-tokens: 777}}}}]\napi-keys:\n  claude:\n    - base-url: {}\n      models: [{{name: {CLAUDE}, alias: fast}}]\n      keys: [{{api-key: sk-fake-claude}}]\n",
        mock.base_url().trim_end_matches("/v1"),
    ));
    let compact = http::post_to(service.port, "/v1/responses/compact", Some(CLIENT_KEY), &[], FIRST);
    assert_eq!(compact.status, 200, "{}", compact.body);
    let compact = compact.json();
    let item = &compact["output"][0];
    assert_eq!(item["type"], "compaction");
    assert!(
        item["encrypted_content"]
            .as_str()
            .unwrap()
            .starts_with("cpa-ag-compact-v1:")
    );
    let item = json!({"type":"compaction","encrypted_content":
        "ck.anthropic-compaction.v1.eyJ0eXBlIjoiY29tcGFjdGlvbiIsImNvbnRlbnQiOiJzdW1tYXJ5Iiwic2lnbmF0dXJlIjoic2lnLWMifQ"});
    let replay = json!({"model":"fast","max_output_tokens":5,"input":[
        {"role":"user","content":"before"}, item, {"role":"user","content":"after"}
    ]});
    let next = post(&service, &replay.to_string());
    assert_eq!(next.status, 200, "{}", next.body);
    let seen = mock.seen();
    assert_eq!(seen.len(), 2);
    assert!(
        seen.iter()
            .all(|request| request.path.split('?').next() == Some("/v1/messages")),
        "{:?}",
        seen.iter().map(|r| &r.path).collect::<Vec<_>>()
    );
    assert!(upstream_body(&seen[0]).get("compaction").is_none());
    let follow = upstream_body(&seen[1]);
    assert_eq!(
        follow["messages"][0]["content"][0],
        json!({"type":"compaction","content":"summary","signature":"sig-c"})
    );
    assert!(!follow["messages"].to_string().contains("before"));
    assert_eq!(service.remaining(), 82);
    assert!(service.terminate().success());
}

#[test]
fn responses_compact_codex_alias_reaches_the_native_codex_endpoint() {
    let mock = Mock::start(vec![Reply::Json(200, COMPACTION.into())]);
    let mut service = start_with(&format!(
        "api-keys:\n  codex:\n    - base-url: {}\n      models: [{{name: gpt-5.4, alias: fast}}]\n      keys: [{{api-key: sk-fake-codex}}]\n",
        mock.base_url(),
    ));
    let reply = http::post_to(
        service.port,
        "/backend-api/codex/responses/compact",
        Some(CLIENT_KEY),
        &[],
        FIRST,
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(reply.json()["object"], "response.compaction");
    let seen = mock.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/v1/responses/compact");
    assert_eq!(seen[0].auth.as_deref(), Some("Bearer sk-fake-codex"));
    assert_eq!(upstream_body(&seen[0])["model"], "gpt-5.4");
    assert_eq!(service.remaining(), 96);
    assert!(service.terminate().success());
}

#[test]
fn responses_input_tokens_refuses_local_count_and_does_not_generate() {
    let mock = Mock::start(vec![]);
    let mut service = start(&mock);
    let reply = http::post_to(service.port, "/v1/responses/input_tokens", Some(CLIENT_KEY), &[], FIRST);
    assert_eq!(reply.status, 400, "{}", reply.body);
    let body = reply.json();
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("no token-counting endpoint")
    );
    assert!(body.get("input_tokens").is_none());
    assert!(mock.seen().is_empty());
    assert_eq!(service.remaining(), 100);
    assert!(service.terminate().success());
}

#[test]
fn responses_input_tokens_counts_owned_history_at_the_upstream_without_debit() {
    const PATH: &str = "/v1/responses/input_tokens";
    let compat = Mock::start(vec![
        Reply::Json(404, "not found".into()),
        Reply::Json(200, CHAT.into()),
    ]);
    let gemini = Mock::start(vec![
        Reply::Json(
            200,
            r#"{"totalTokens":7,"usageMetadata":{"totalTokenCount":900}}"#.into(),
        ),
        Reply::Json(200, r#"{"totalTokens":11}"#.into()),
    ]);
    let mut service = start_with(&format!(
        "routing: {{providers: {{order: [up-a, mock-google]}}}}\n{}  gemini:\n    - name: mock-google\n      base-url: {}\n      keys: [{{api-key: AIza-fake-upstream}}]\n      models: [{{name: gemini-2.5-flash, alias: fast}}]\n",
        upstreams(&[up_a(&compat)]),
        gemini.base_url().trim_end_matches("/v1"),
    ));
    let first = post(&service, FIRST);
    assert_eq!(first.status, 200, "{}", first.body);
    let first = first.json();
    let id = first["id"].as_str().unwrap();
    let follow = json!({"model":"fast","input":"again","previous_response_id":id}).to_string();
    let foreign = http::post_to(service.port, PATH, Some(OTHER_KEY), &[], &follow);
    assert_eq!(foreign.status, 400, "{}", foreign.body);
    assert_eq!(foreign.json()["error"]["code"], "previous_response_not_found");
    let streaming = http::post_to(
        service.port,
        PATH,
        Some(CLIENT_KEY),
        &[],
        r#"{"model":"fast","input":"first","stream":true}"#,
    );
    assert_eq!(streaming.status, 400, "{}", streaming.body);
    assert!(gemini.seen().is_empty());
    for (body, expected) in [(&follow[..], 7), (FIRST, 11)] {
        let reply = http::post_to(service.port, PATH, Some(CLIENT_KEY), &[], body);
        assert_eq!(reply.status, 200, "{}", reply.body);
        assert_eq!(header(&reply.head, "content-type").as_deref(), Some("application/json"));
        assert_eq!(
            reply.json(),
            json!({"object":"response.input_tokens","input_tokens":expected})
        );
    }
    assert_eq!(
        compat.seen().iter().map(|r| r.path.as_str()).collect::<Vec<_>>(),
        ["/v1/responses", "/v1/chat/completions"],
        "only the initial generation may send to the compatibility target"
    );
    let seen = gemini.seen();
    assert_eq!(seen.len(), 2);
    assert!(
        seen.iter()
            .all(|r| r.path == "/v1beta/models/gemini-2.5-flash:countTokens")
    );
    assert_eq!(
        upstream_body(&seen[0]),
        json!({"contents":[{"role":"user","parts":[{"text":"first"}]},{"role":"model","parts":[{"text":"answer"}]},{"role":"user","parts":[{"text":"again"}]}]})
    );
    assert_eq!(
        upstream_body(&seen[1]),
        json!({"contents":[{"role":"user","parts":[{"text":"first"}]}]})
    );
    assert_eq!(service.remaining(), 95);
    assert_eq!(service.remaining_of(OTHER_KEY), 10);
    assert!(service.terminate().success());
}

fn retained_stream_observation(service: &Service, present: bool) -> Option<Vec<Value>> {
    let deadline = Instant::now() + WAIT / 2;
    let path = loop {
        if let Some(id) = service
            .log()
            .lines()
            .rev()
            .filter(|l| l.contains("POST") && l.contains(RESPONSES_PATH))
            .filter_map(|l| l.split("] [").nth(1))
            .find(|id| id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            break format!("/admin/v0/logs/requests/{id}");
        }
        assert!(Instant::now() < deadline, "missing ordinary access line");
        thread::sleep(Duration::from_millis(10));
    };
    let read = |path| {
        request_with_header(
            service,
            "GET",
            path,
            "Authorization",
            &format!("Bearer {MANAGEMENT_KEY}"),
        )
    };
    assert_eq!(
        request_with_header(
            service,
            "POST",
            "/admin/v0/usage/queue/drain?count=10",
            "Authorization",
            &format!("Bearer {MANAGEMENT_KEY}"),
        )
        .status,
        200
    );
    loop {
        let reply = read(&path);
        match reply.status {
            200 => {
                assert!(present, "unexpected native admission");
                return Some(reply.body.lines().map(|l| serde_json::from_str(l).unwrap()).collect());
            }
            404 if Instant::now() >= deadline => {
                assert!(!present, "missing native admission");
                return None;
            }
            404 => thread::sleep(Duration::from_millis(15)),
            _ => panic!("unexpected guarded read status"),
        }
    }
}

#[test]
fn observed_native_stream_excludes_translated_chat() {
    let mock = Mock::start(vec![Reply::Json(404, "not found".into()), sse(Some(7))]);
    let service = start_with_response_logs(
        &upstreams(&[up_a(&mock)]),
        "responses: {native-continuation-exclude: ['*']}\n",
        true,
    );
    let before = service.revision();
    let reply = post(&service, r#"{"model":"fast","input":"stream","stream":true}"#);
    assert_eq!(reply.status, 200);
    assert_eq!(reply.body.matches("event: response.completed").count(), 1);
    let seen = mock.seen();
    assert_eq!(
        seen.iter().map(|r| r.path.as_str()).collect::<Vec<_>>(),
        [RESPONSES_PATH, CHAT_PATH]
    );
    service.wait_remaining(93);
    let lines = attempts(&service, 1);
    assert_eq!(service.revision(), before + 1);
    assert_eq!(lines.len(), 1);
    assert_eq!(number(&lines[0], "charged"), 7);
    assert!(retained_stream_observation(&service, false).is_none());
}

#[test]
fn observed_native_stream_does_not_attribute_anonymous_or_failed_events() {
    for terminal in [json!({"error":{}}), json!({"type":"response.failed"})] {
        let Reply::Sse { mut events, .. } = native_sse() else {
            unreachable!()
        };
        let mut progress: Value = serde_json::from_str(&events[0]).unwrap();
        progress["type"] = json!("response.in_progress");
        progress["response"]["usage"] = json!({"input_tokens":2,"output_tokens":5,"total_tokens":7});
        *events.last_mut().unwrap() = progress.to_string();
        let hold_before = Some(events.len());
        events.push(terminal.to_string());
        let mock = Mock::start(vec![Reply::Sse {
            events,
            hold_before,
            truncate: false,
        }]);
        let service = start_with_response_logs(
            &upstreams(&[up_a(&mock)]),
            "responses: {native-continuation-exclude: ['*']}\n",
            true,
        );
        let before = service.revision();
        read_content_then_release_error(&service, &mock);
        service.wait_remaining(93);
        let lines = attempts(&service, 1);
        assert_eq!(service.revision(), before + 1);
        assert_eq!(lines.len(), 1);
        assert_eq!(number(&lines[0], "status"), 502);
        assert_eq!(mock.seen().len(), 1);
        let rows = retained_stream_observation(&service, true).unwrap();
        let result = rows.iter().find(|r| r["kind"] == "attempt_result").unwrap();
        assert_eq!(result["outcome"], "failed");
        assert_eq!(result["charged"], 7);
        assert!(result.get("failure").is_none());
        assert_eq!(rows.last().unwrap()["terminal"], "eof");
    }
}
