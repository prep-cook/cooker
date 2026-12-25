//! The members of a usage record that name the client's session and peer, and the facts
//! only some requests carry.

use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::usage::{ask, managed, sse, start, usage_records};
use crate::mock::{Mock, Reply};
use crate::service::Service;
use crate::{CLIENT_KEY, UPSTREAM_KEY, WAIT, http, mock};

const CHAT: &str = "/v1/chat/completions";
const MESSAGES: &str = "/v1/messages";
const MODEL: &str = "claude-sonnet-4-5-20250929";

fn post(service: &Service, path: &str, headers: &[(&str, &str)], body: &Value) {
    let reply = http::post_to(service.port, path, Some(CLIENT_KEY), headers, &body.to_string());
    assert_eq!(reply.status, 200, "{}\n{}", reply.body, service.log());
}

#[test]
fn client_headers_name_the_session_and_peer() {
    let mock = Mock::start(vec![Reply::Json(
        200,
        json!({"id":"msg","type":"message","role":"assistant","model":MODEL,
            "content":[{"type":"text","text":"hi"}],"stop_reason":"end_turn","stop_sequence":null,
            "usage":{"input_tokens":5,"output_tokens":2}})
        .to_string(),
    )]);
    let service = start("claude", MODEL, &mock, "");
    let mut request = ask(false);
    request["generate"] = json!(false);
    post(
        &service,
        MESSAGES,
        &[
            ("x-claude-code-session-id", "main-session"),
            ("x-claude-code-agent-id", "worker"),
            ("x-forwarded-for", "203.0.113.1"),
            ("x-forwarded-for", "203.0.113.2"),
            ("user-agent", "usage-agent/1"),
        ],
        &request,
    );
    let record = &usage_records(&service)[0];
    assert_eq!(record["session_source"], "header", "{record}");
    let (session, parent) = (&record["session_id"], &record["parent_session_id"]);
    assert!(session.is_string() && parent.is_string(), "{record}");
    assert_ne!(session, parent, "{record}");
    assert_eq!(record["x_forwarded_for"], "203.0.113.1, 203.0.113.2");
    assert_eq!(record["user_agent"], "usage-agent/1");
    assert_eq!(record["generate"], false);
}

/// Waits until the only credential has recorded `successes` answers.
fn await_outcomes(service: &Service, successes: u64) {
    let deadline = Instant::now() + WAIT;
    loop {
        let usage = managed(service, "GET", "/admin/v0/usage/upstream-keys");
        let recorded: u64 = usage["upstream_keys"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|key| key["provider"] == "up")
            .filter_map(|key| key["success"].as_u64())
            .sum();
        if recorded == successes {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{successes} answers were not recorded: {usage}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Without a session of its own a conversation is named by its prefix; one that leaves a
/// known conversation is its fork.
#[test]
fn an_lcp_pick_names_the_session_and_its_fork() {
    let mock = Mock::start(vec![mock::completion(7)]);
    let base = mock.base_url();
    let mut service = Service::with_config_in(std::path::Path::new("/var/tmp"), |port, data| {
        format!(
            "server: {{host: 127.0.0.1, port: {port}}}\nrouting: {{session-affinity: true}}\nmanagement: {{secret-key: dummy-par-management}}\nobservability: {{usage: {{usage-statistics-enabled: true}}}}\naccess: {{control-keys: [{{ref: demo, key: {CLIENT_KEY}}}]}}\nquota: {{directory: {}}}\napi-keys:\n  openai-compatibility:\n    - name: up\n      base-url: {base}\n      keys: [{{api-key: {UPSTREAM_KEY}}}]\n      models: [{{name: up-model, alias: pub}}]\n",
            data.display(),
        )
    });
    service.quota_init(1_000_000_000);
    service.start();
    let said = |role: &str, text: &str| json!({"role":role,"content":text});
    let opening = [
        said("system", "You are a careful assistant."),
        said("user", "Name three rivers of Europe."),
    ];
    let mut longer = opening.to_vec();
    longer.extend([said("assistant", "Hel"), said("user", "Which is longest?")]);
    let mut forked = opening.to_vec();
    forked.extend([said("assistant", "Another answer"), said("user", "Which is widest?")]);
    for (sent, messages) in [opening.to_vec(), longer, forked].into_iter().enumerate() {
        // An answered conversation is known to the next request only once its outcome is
        // recorded, which follows the answer.
        await_outcomes(&service, sent as u64);
        post(&service, CHAT, &[], &json!({"model":"pub","messages":messages}));
    }
    let records = usage_records(&service);
    for record in &records {
        assert_eq!(record["session_source"], "lcp", "{record}");
    }
    assert!(records[0]["session_id"].is_string(), "{records:?}");
    assert_eq!(records[1]["session_id"], records[0]["session_id"], "{records:?}");
    assert!(records[1].get("node_kind").is_none(), "{records:?}");
    assert_eq!(records[2]["node_kind"], "fork", "{records:?}");
    assert_eq!(records[2]["is_fork"], true, "{records:?}");
    assert_eq!(records[2]["parent_session_id"], records[0]["session_id"], "{records:?}");
}

#[test]
fn a_claude_stream_without_usage_is_not_a_measured_one() {
    let stream = |usage: Option<Value>| {
        let mut start = json!({"type":"message_start","message":{"id":"msg","type":"message",
            "role":"assistant","model":MODEL,"content":[],"stop_reason":null,"stop_sequence":null}});
        if let Some(usage) = usage {
            start["message"]["usage"] = usage;
        }
        sse(&[
            start,
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null}}),
            json!({"type":"message_stop"}),
        ])
    };
    let mock = Mock::start(vec![
        stream(None),
        stream(Some(json!({"input_tokens":5,"output_tokens":1}))),
    ]);
    let service = start("claude", MODEL, &mock, ", claude-cache-telemetry: true");
    post(&service, MESSAGES, &[], &ask(true));
    post(&service, MESSAGES, &[], &ask(true));
    let records = usage_records(&service);
    assert_eq!(records.len(), 2, "{records:?}");
    assert_eq!(records[0]["usage_observed"], false, "{records:?}");
    assert_eq!(records[0]["tokens"]["total_tokens"], 0, "{records:?}");
    assert_eq!(records[0]["failed"], false);
    assert!(records[1].get("usage_observed").is_none(), "{records:?}");
}

/// The record's id is the request's, whose last 8 characters the access log shows.
fn assert_logged_id(service: &Service, record: &Value, path: &str) {
    let id = record["request_id"].as_str().unwrap();
    assert_eq!(id.len(), 36, "{record}");
    assert_eq!(record["trace_id"], id, "{record}");
    let needle = format!("\"{path}\"");
    let shown = format!("[{}]", &id[28..]);
    let deadline = Instant::now() + WAIT;
    while !service
        .log()
        .lines()
        .any(|line| line.contains(&shown) && line.contains(&needle))
    {
        assert!(Instant::now() < deadline, "{id} not logged:\n{}", service.log());
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Both attempts of a failed-over request carry its id, and so does a background response,
/// which is answered before it runs.
#[test]
fn records_carry_the_id_the_access_log_shows() {
    let failing = Mock::start(vec![Reply::Json(
        500,
        json!({"error":{"message":"temporary"}}).to_string(),
    )]);
    let serving = Mock::start(vec![mock::completion(7), mock::completion(7)]);
    let (first, second) = (failing.base_url(), serving.base_url());
    let mut service = Service::with_config_in(std::path::Path::new("/var/tmp"), |port, data| {
        format!(
            "server: {{host: 127.0.0.1, port: {port}}}\nrouting: {{providers: {{order: [a, b]}}}}\nresponses: {{native-continuation-exclude: ['*']}}\nmanagement: {{secret-key: dummy-par-management}}\nobservability: {{usage: {{usage-statistics-enabled: true}}}}\naccess: {{control-keys: [{{ref: demo, key: {CLIENT_KEY}}}]}}\nquota: {{directory: {}}}\napi-keys:\n  openai-compatibility:\n    - name: a\n      base-url: {first}\n      keys: [{{api-key: {UPSTREAM_KEY}-a}}]\n      models: [{{name: up-model, alias: pub}}]\n    - name: b\n      base-url: {second}\n      keys: [{{api-key: {UPSTREAM_KEY}-b}}]\n      models: [{{name: up-model, alias: pub}}]\n",
            data.display(),
        )
    });
    service.quota_init(1_000_000_000);
    service.start();
    let records = |count: usize| {
        let deadline = Instant::now() + WAIT;
        let mut records = Vec::new();
        while records.len() < count {
            assert!(Instant::now() < deadline, "{records:?}\n{}", service.log());
            records.extend(usage_records(&service));
            std::thread::sleep(Duration::from_millis(5));
        }
        records
    };
    post(&service, CHAT, &[], &ask(false));
    let attempts = records(2);
    assert_eq!(attempts[0]["failed"], true, "{attempts:?}");
    assert_eq!(attempts[1]["request_id"], attempts[0]["request_id"], "{attempts:?}");
    for record in &attempts {
        assert_logged_id(&service, record, CHAT);
    }
    let body = json!({"model":"pub","input":"hi","background":true});
    post(&service, "/v1/responses", &[], &body);
    assert_logged_id(&service, &records(1)[0], "/v1/responses");
}
