//! The requests a Responses client puts on the wire against the recordings in
//! `ck-provider/tests/fixtures/codex_*.json`: address, headers and body.

use ck_config::Config;
use ck_provider::codec::Operation;
use ck_provider::exec::FailureScope;
use serde_json::{Value, json};

use crate::common::*;
use crate::support::upstream::{Captured, Reply, StreamUpstream};
use crate::support::{Exchange, Streams, credential};

fn fixture(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap()
}

/// The recorded attempt of `case` against `upstream`.
fn recorded_exchange(case: &Value, upstream: &StreamUpstream) -> Exchange {
    let mut credential = credential("codex", &upstream.url(), "");
    credential.attributes.remove("api_key");
    credential.metadata = case["metadata"].as_object().cloned().unwrap_or_default();
    for (name, value) in case["attributes"].as_object().into_iter().flatten() {
        credential
            .attributes
            .insert(name.clone(), value.as_str().unwrap().into());
    }
    let mut exchange = Exchange::new(credential, case["model"].as_str().unwrap(), "/v1/responses");
    exchange.cfg = Config::parse(case["config"].as_str().unwrap_or_default()).unwrap();
    for (name, value) in case["headers"].as_object().into_iter().flatten() {
        exchange.headers.insert(
            http::HeaderName::try_from(name.as_str()).unwrap(),
            value.as_str().unwrap().parse().unwrap(),
        );
    }
    let body = case["payload"].as_str().unwrap().as_bytes();
    let session = ck_provider::session::extract_session_id(&exchange.headers, body, &Default::default());
    exchange.session = (!session.is_empty()).then(|| ck_provider::session::bound_session_identity(&session));
    exchange
}

/// What `sent` differs from the recorded headers in; the lines the connection writes are left out.
fn header_differences(sent: &Captured, want: &Value, api_key: bool) -> Vec<String> {
    let skip = |name: &str| matches!(name, "host" | "content-length" | "referer");
    let want = want.as_object().unwrap();
    let mut differences = Vec::new();
    for (name, values) in want.iter().filter(|(name, _)| !skip(name)) {
        let recorded = values[0].as_str().unwrap();
        let expected = if name == "user-agent" && api_key {
            "cooker"
        } else {
            recorded
        };
        let got = sent.header(name);
        // A session id made for the request is new each time.
        if name == "session_id" && uuid::Uuid::parse_str(recorded).is_ok() {
            if got.is_none_or(|got| uuid::Uuid::parse_str(got).is_err()) {
                differences.push(format!("{name}: {got:?} is no UUID"));
            }
        } else if got != Some(expected) {
            differences.push(format!("{name}: {got:?} != {expected:?}"));
        }
    }
    for (name, value) in &sent.headers {
        let name = name.to_ascii_lowercase();
        if !skip(&name) && !want.contains_key(&name) {
            differences.push(format!("extra {name}: {value}"));
        }
    }
    differences
}

/// What `sent` differs from the recorded body in.
fn body_differences(sent: &Captured, want: &str) -> Vec<String> {
    let (got, want) = (json_body(sent), fixture(want));
    let (got, want) = (got.as_object().unwrap(), want.as_object().unwrap());
    let names: std::collections::BTreeSet<&String> = got.keys().chain(want.keys()).collect();
    names
        .into_iter()
        .filter(|name| got.get(*name) != want.get(*name))
        .map(|name| format!("{name}: {:?} != {:?}", got.get(name), want.get(name)))
        .collect()
}

/// The recorded server filled in an empty `instructions`, which a key at a relay no longer gets.
fn at_a_relay(want: &str) -> String {
    let mut want = fixture(want);
    if want["instructions"] == "" {
        want.as_object_mut().unwrap().remove("instructions");
    }
    want.to_string()
}

type Outcome = Result<(), ck_provider::exec::ExecError>;

/// Sends the request of `case` and returns what reached `upstream`.
async fn send(case: &Value, upstream: &StreamUpstream) -> (Vec<Captured>, Outcome) {
    let (streams, exchange) = (Streams::new(), recorded_exchange(case, upstream));
    let compact = case["alt"] == "responses/compact" || case["call"] == "compact";
    let operation = if compact {
        Operation::Compact
    } else {
        Operation::Generate
    };
    let mut body = fixture(case["payload"].as_str().unwrap());
    body["stream"] = json!(case["stream"] == true || case["call"] == "stream");
    let body = body.to_string();
    let (executor, body) = (executor(), body.as_bytes());
    let on = (&executor, case["exec_metadata"]["execution_session_id"].as_str());
    let (started, id, _request) = run_on(on, &streams, &exchange, "responses", operation, body, 64).await;
    let outcome = match started {
        Ok(started) => finish(&streams, started, id).await.0,
        Err(error) => Err(error),
    };
    (upstream.captured(), outcome)
}

/// The recorded `body` with the fields a Responses client's request gets on top: the recording
/// client is Codex itself, whose body went out without them.
fn for_responses(body: &str) -> String {
    let mut body = fixture(body);
    let fields = body.as_object_mut().unwrap();
    for (name, value) in [
        ("include", json!(["reasoning.encrypted_content"])),
        ("store", json!(false)),
        ("stream", json!(true)),
    ] {
        fields.entry(name).or_insert(value);
    }
    if fields.contains_key("tools") {
        fields.entry("parallel_tool_calls").or_insert(json!(true));
    }
    for item in fields["input"].as_array_mut().into_iter().flatten() {
        if item["type"] == "reasoning" && item["summary"].is_null() {
            item["summary"] = json!([]);
        }
    }
    body.to_string()
}

/// The streaming endpoint takes the compact body with generation controls and a trigger.
fn for_compact_stream(body: &str) -> String {
    let mut body = fixture(body);
    body["stream"] = json!(true);
    body["store"] = json!(false);
    body["input"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"compaction_trigger"}));
    body.to_string()
}

fn compact_reply() -> Reply {
    Reply::sse(concat!(
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"compaction\",\"id\":\"cmp_1\",\"encrypted_content\":\"mock\"}}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"output\":[]}}\n\n",
    ))
}

/// What `sent` differs from the recorded request `want` in.
fn request_differences(sent: &Captured, want: &Value, api_key: bool) -> Vec<String> {
    let body = want["body"].as_str().filter(|_| want["method"] == "POST");
    // A Responses client's cache key also names the session.
    let mut headers = want["headers"].clone();
    let compact = want["path"] == "/responses/compact";
    let path = if compact && !api_key {
        headers["accept"] = json!(["text/event-stream"]);
        "/responses"
    } else {
        want["path"].as_str().unwrap()
    };
    if let Some(key) = body.and_then(|body| fixture(body)["prompt_cache_key"].as_str().map(str::to_owned)) {
        headers["session-id"] = json!([key]);
    }
    let mut differences = header_differences(sent, &headers, api_key);
    if sent.path != path || sent.method != want["method"].as_str().unwrap() {
        differences.push(format!("{} {}", sent.method, sent.path));
    }
    if let Some(body) = body {
        let body = match (compact, api_key) {
            (true, false) => for_compact_stream(body),
            (true, true) => body.to_owned(),
            (false, _) => for_responses(body),
        };
        let body = if api_key { at_a_relay(&body) } else { body };
        differences.extend(body_differences(sent, &body));
    }
    differences
}

#[tokio::test]
async fn responses_requests_match_the_recordings() {
    let base = fixture(include_str!("../../../ck-provider/tests/fixtures/codex_go.json"));
    let newer = fixture(include_str!(
        "../../../ck-provider/tests/fixtures/codex_go_v8.0.35.json"
    ));
    let newer = newer["executor"].as_array().unwrap();
    let mut failures = Vec::new();
    for case in base["executor"].as_array().unwrap() {
        let name = &case["name"];
        let case = newer.iter().find(|c| c["name"] == *name).unwrap_or(case);
        if case["source"] == "claude" || case["resolved_compat"] == true {
            continue;
        }
        let api_key = case["attributes"].get("api_key").is_some();
        let reply = if case["alt"] == "responses/compact" && !api_key {
            compact_reply()
        } else {
            Reply::status(
                case["upstream_status"].as_u64().unwrap() as u16,
                case["upstream_type"].as_str().unwrap(),
                case["upstream_body"].as_str().unwrap().to_owned(),
            )
        };
        let path = case["upstream"]["path"].as_str().unwrap_or("/responses");
        let replies = match case["redirect"].as_u64() {
            Some(status) => vec![
                Reply::status(status as u16, "text/plain", "").header("location", path),
                reply,
            ],
            None => vec![reply],
        };
        let upstream = StreamUpstream::start(replies).await;
        let (sent, outcome) = send(case, &upstream).await;
        let hops = match case["hops"].as_array() {
            Some(hops) => hops.iter().collect(),
            None => vec![&case["upstream"]],
        };
        if sent.len() != hops.len() {
            failures.push(format!("{name}: {} requests, {outcome:?}", sent.len()));
            continue;
        }
        for (sent, want) in sent.iter().zip(hops) {
            let differences = request_differences(sent, want, api_key);
            failures.extend(differences.into_iter().map(|d| format!("{name}: {d}")));
        }
        // Two recorded answers leave out the item ids a Responses answer needs, and an
        // overload the upstream reports before any output is a 502 here; `failures.rs` checks
        // the end of such streams.
        if [
            "oauth_stream_truncated",
            "oauth_bootstrap_holds_then_releases",
            "oauth_bootstrap_overload_failover",
        ]
        .contains(&name.as_str().unwrap())
        {
            continue;
        }
        let output = &case["output"];
        let want = output.get("error").or(output.get("stream_error"));
        match (want, outcome) {
            (Some(want), Err(error)) => {
                let limited = error.status == 429 && error.scope == FailureScope::Credential;
                if want["status"] != error.status
                    || want["credential_scoped"] != limited
                    || want["retry_after_s"].as_f64() != error.retry_after.map(|d| d.as_secs_f64())
                {
                    failures.push(format!("{name}: {error:?} != {want}"));
                }
            }
            (None, Ok(())) => {}
            (want, outcome) => failures.push(format!("{name}: {outcome:?}, recorded {want:?}")),
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Sign in with ChatGPT: its own token, address and headers, and no request without a token.
#[tokio::test]
async fn siwc_requests_match_the_recordings() {
    let cases = fixture(include_str!("../../../ck-provider/tests/fixtures/codex_siwc_go.json"));
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "amd64"
    };
    let mut failures = Vec::new();
    for case in cases["cases"].as_array().unwrap() {
        let (name, call) = (&case["name"], case["call"].as_str().unwrap());
        // `socket.rs` checks the frame of a turn and `exec_media.rs` an image request.
        if matches!(call, "image" | "websocket") {
            continue;
        }
        let reply = if call == "compact" {
            compact_reply()
        } else {
            Reply::sse(sse())
        };
        let upstream = StreamUpstream::start([reply]).await;
        let mut case = case.clone();
        if name == "missing_token" {
            // Only a boolean enables sign-in. Keep this case on the missing-token path.
            assert_eq!(case["metadata"]["use_siwc"], "true");
            case["metadata"]["use_siwc"] = json!(true);
        }
        let (sent, outcome) = send(&case, &upstream).await;
        if let Some(message) = case["error"].as_str() {
            let error = outcome.expect_err("no token");
            assert_eq!(case["status"], error.status, "{name}");
            assert_eq!(String::from_utf8_lossy(&error.body), message, "{name}");
            assert!(sent.is_empty(), "{name}: nothing is sent");
            continue;
        }
        if let Err(error) = outcome {
            failures.push(format!("{name}: {error:?}"));
        }
        let mut headers = case["sent_headers"].clone();
        if let Some(agent) = headers.get_mut("user-agent") {
            let recorded = agent[0].as_str().unwrap();
            agent[0] = recorded.replace("amd64", arch).into();
        }
        let body = case["body"].as_str().unwrap();
        let (path, body) = if call == "compact" {
            headers["accept"] = json!(["text/event-stream"]);
            ("/responses", for_compact_stream(body))
        } else {
            (case["path"].as_str().unwrap(), body.to_owned())
        };
        let mut differences = header_differences(&sent[0], &headers, false);
        differences.extend(body_differences(&sent[0], &body));
        assert_eq!(sent[0].path, path, "{name}");
        failures.extend(differences.into_iter().map(|d| format!("{name}: {d}")));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A history with web search calls gets the web search tool even on an API-key source.
#[tokio::test]
async fn replayed_web_searches_bring_their_tool() {
    let cases = fixture(include_str!(
        "../../../ck-provider/tests/fixtures/codex_web_search_history_go.json"
    ));
    let mut failures = Vec::new();
    for case in cases["executor"].as_array().unwrap() {
        let (name, call) = (&case["name"], case["call"].as_str().unwrap());
        if call == "websocket" {
            continue;
        }
        let mut case = case.clone();
        case["model"] = "gpt-6.1-sol".into();
        case["attributes"] = json!({"api_key": "test"});
        if let Some(plan) = case["plan"].as_str() {
            case["attributes"]["plan_type"] = plan.into();
        }
        if case["lite_header"] == true {
            case["headers"] = json!({"x-openai-internal-codex-responses-lite": "true"});
        }
        if case["no_image"] == true {
            case["config"] = "multimedia:\n  disable-image-generation: true\n".into();
        }
        let upstream = StreamUpstream::start([Reply::sse(sse())]).await;
        let (sent, _) = send(&case, &upstream).await;
        let differences = body_differences(&sent[0], &at_a_relay(case["sent"].as_str().unwrap()));
        failures.extend(differences.into_iter().map(|d| format!("{name}: {d}")));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
