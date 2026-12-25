//! What one Go scenario is compared against: the wire, the capture, the output and the usage.

use super::*;
use crate::openai_compat_usage::{Captured, Report};
use harness::{error_json, frame_values, native_events, response_format};

/// The buffered output, the stream's items and the failure, whichever the executor gave.
pub(super) async fn run(
    name: &str,
    result: Result<ExecResponse, ExecError>,
) -> (Option<String>, Vec<String>, Option<Value>) {
    let mut output = None;
    let mut chunks = Vec::new();
    let mut error = None;
    match result {
        Err(e) => error = Some(error_json(&e)),
        Ok(response) => match response.body {
            ResponseBody::Buffered(bytes) => output = Some(String::from_utf8_lossy(&bytes).into_owned()),
            ResponseBody::Stream(mut stream) => {
                while let Some(item) = stream.next().await {
                    assert!(error.is_none(), "{name}: stream item after an error");
                    match item {
                        Ok(bytes) => chunks.push(String::from_utf8_lossy(&bytes).into_owned()),
                        Err(e) => error = Some(error_json(&e)),
                    }
                }
            }
        },
    }
    (output, chunks, error)
}

/// The URL the executor chose and the request the upstream received.
pub(super) fn check_wire(
    s: &Value,
    cred: &Credential,
    url: Option<&str>,
    got: Option<String>,
    problems: &mut Vec<String>,
) {
    if url != s["url"].as_str() {
        problems.push(format!("url: {url:?} != {:?}", s["url"]));
    }
    let want = s["request"].as_str().map(|raw| {
        if crate::registry::dynamic::auth_kind(cred) == Some("apikey") {
            crate::openai_compat_usage::api_key_wire(raw)
        } else {
            raw.to_owned()
        }
    });
    if !same_request(s, got.as_deref(), want.as_deref()) {
        problems.push(format!("request:\n  rust: {got:?}\n  expected: {want:?}"));
    }
}

/// Two scenarios differ from Go in the body on purpose; their other headers and body match.
fn same_request(s: &Value, got: Option<&str>, want: Option<&str>) -> bool {
    let name = s["name"].as_str().unwrap();
    if matches!(name, "shapes_responses_request" | "tools_clamped_to_200") {
        let (got_head, got_body) = got.unwrap().split_once("\r\n\r\n").unwrap();
        let (want_head, want_body) = want.unwrap().split_once("\r\n\r\n").unwrap();
        let got_body: Value = serde_json::from_str(got_body).unwrap();
        let mut want_body: Value = serde_json::from_str(want_body).unwrap();
        let input: Value = serde_json::from_str(s["payload"].as_str().unwrap()).unwrap();
        if name == "shapes_responses_request" {
            want_body["safety_identifier"] = input["safety_identifier"].clone();
        } else {
            want_body["tools"] = input["tools"].clone();
            want_body["tools"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({"type":"x_search"}));
        }
        let headers = |head: &str| {
            head.lines()
                .filter(|line| !line.starts_with("Content-Length:"))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        got_body == want_body && headers(got_head) == headers(want_head)
    } else {
        got == want
    }
}

/// Capture: one logged attempt per request the upstream received, none otherwise.
pub(super) fn check_capture(
    s: &Value,
    cred: &Credential,
    addr: &str,
    raw: Option<Vec<u8>>,
    events: Vec<Captured>,
    problems: &mut Vec<String>,
) {
    if let Some(raw) = raw {
        let up = &s["upstream"];
        let status = up["status"].as_u64().unwrap() as u16;
        let get = raw.starts_with(b"GET ");
        let attempt = HttpAttempt {
            raw: &raw,
            // The URL Go chose, as the rewrite sent it to the mock.
            url: &redirect(s["url"].as_str().unwrap_or_default(), addr),
            provider: "xai",
            credential: cred,
            // The video poll is a GET that logs its payload.
            logged_body: get.then(|| s["payload"].as_str().unwrap()),
            status,
            headers: up["headers"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|h| (h[0].as_str().unwrap().to_owned(), h[1].as_str().unwrap().to_owned()))
                .collect(),
            body: up["body"].as_str().unwrap(),
            // A stream is logged line by line; a JSON answer (the compact a
            // compaction trigger runs) is read whole.
            logged: if s["op"] == "stream" && (200..300).contains(&status) && !json_reply(up) {
                Logged::Lines
            } else {
                Logged::Whole
            },
        };
        for problem in http_capture_problems(&events, &attempt) {
            problems.push(problem);
        }
    } else {
        if !events.is_empty() {
            problems.push(format!("capture without an upstream attempt: {events:?}"));
        }
    }
}

/// Whether a recorded upstream reply is a JSON document rather than an event stream.
fn json_reply(upstream: &serde_json::Value) -> bool {
    upstream["headers"].as_array().into_iter().flatten().any(|h| {
        h[0].as_str().is_some_and(|n| n.eq_ignore_ascii_case("content-type"))
            && h[1].as_str().is_some_and(|v| v.starts_with("application/json"))
    })
}

pub(super) fn check_output(s: &Value, output: Option<&str>, problems: &mut Vec<String>) {
    let name = s["name"].as_str().unwrap();
    if matches!(
        name,
        "x_search_internal_calls_filtered" | "reasoning_output_normalized_execute"
    ) {
        let events = native_events(s);
        let want = &events.last().unwrap()["response"];
        let got: Value = serde_json::from_str(output.unwrap()).unwrap();
        if &got != want {
            problems.push(format!("output: {got} != {want}"));
        }
    } else if output != s["output"].as_str() {
        problems.push(format!("output: {output:?} != {:?}", s["output"]));
    }
}

pub(super) fn check_frames(s: &Value, chunks: &[String], problems: &mut Vec<String>) {
    let name = s["name"].as_str().unwrap();
    let go_chunks: Vec<&str> = s["chunks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let want: Vec<String> = if response_format(s) == Format::OpenAIResponse {
        let mut framer = crate::xlate::stream::ResponsesFramer::default();
        let mut frames: Vec<Bytes> = Vec::new();
        for chunk in &go_chunks {
            frames.extend(framer.write(chunk.as_bytes()));
        }
        frames.extend(framer.flush());
        frames.iter().map(|f| String::from_utf8_lossy(f).into_owned()).collect()
    } else {
        go_chunks
            .iter()
            .filter_map(|c| crate::xlate::stream::frame(response_format(s), c.as_bytes()))
            .map(|f| String::from_utf8_lossy(&f).into_owned())
            .collect()
    };
    let want = if matches!(
        name,
        "reasoning_text_events_normalized_stream" | "replay_execution_session_without_caller"
    ) {
        native_events(s)
    } else {
        frame_values(&want)
    };
    let mut got = frame_values(chunks);
    if name == "x_search_stream_keeps_client_same_name_tool" {
        // Compare the client call to Go's original recording. Hosted traces remain native
        // for Responses clients; exec_xai's hosted-trace table covers that separate contract.
        got.retain(|event| event["item"]["call_id"] != "xs_call");
        for event in &mut got {
            if let Some(index) = event.get_mut("output_index") {
                *index = Value::from(index.as_u64().unwrap() - 1);
            }
            if let Some(output) = event.pointer_mut("/response/output").and_then(Value::as_array_mut) {
                output.retain(|item| item["call_id"] != "xs_call");
            }
        }
    }
    if got != want {
        problems.push(format!("frames: {got:?} != {want:?}"));
    }
}

pub(super) fn check_usage(s: &Value, reports: &[Report], failed: bool, problems: &mut Vec<String>) {
    // Go publishes at most one record per attempt; the server publishes what the
    // executor's reports say (the rules of ck-server's usage_record.rs, including
    // `discard` for an error Go raises before its reporter exists), compared with
    // Go's record or its absence. The server tracks no record for CountTokens.
    let want = s.get("usage").filter(|u| !u.is_null()).cloned();
    if s["op"] != "count" {
        let got = published(reports, failed);
        if got != want {
            problems.push(format!("usage: {got:?} != {want:?}"));
        }
    }
}

pub(super) fn check_error(s: &Value, error: Option<Value>, problems: &mut Vec<String>) {
    let mut want_error = s["error"].clone();
    if !want_error.is_null() {
        let plain = want_error["status"] == 0;
        if plain {
            // A plain Go error: the handler answers 500.
            want_error["status"] = 500.into();
        }
        want_error["plain"] = plain.into();
    }
    let error = error.unwrap_or(Value::Null);
    if error != want_error {
        problems.push(format!("error: {error} != {want_error}"));
    }
}
