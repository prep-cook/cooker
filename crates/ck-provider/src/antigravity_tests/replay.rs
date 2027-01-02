use super::*;

/// A client answer, its `usage` reduced to the counts that are not zero: Go writes 0 for a
/// count the upstream left out, where the answer read here leaves it out and carries the
/// upstream's own total under `x_ck`, which only the response ingress reads. A Claude
/// `message_start` carries the counts reported so far, where Go always writes zeros.
pub(super) fn answered(text: &str) -> String {
    static USAGE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let usage = USAGE.get_or_init(|| {
        let counts = r#""usage": ?(\{(?:[^{}]|\{(?:[^{}]|\{[^{}]*\})*\})*\})"#;
        regex::Regex::new(&format!(
            r#"("stop_reason": ?null, ?"stop_sequence": ?null, ?)?{counts}"#
        ))
        .unwrap()
    });
    fn counted(value: &mut Value) -> bool {
        match value {
            Value::Object(members) => {
                members.retain(|name, value| name != "x_ck" && counted(value));
                !members.is_empty()
            }
            Value::Number(count) => count.as_u64() != Some(0),
            _ => true,
        }
    }
    let text = usage.replace_all(text, |found: &regex::Captures<'_>| {
        if let Some(start) = found.get(1) {
            return format!(r#"{}"usage":<so far>"#, start.as_str());
        }
        let mut counts: Value = serde_json::from_str(&found[2]).unwrap();
        counted(&mut counts);
        format!(r#""usage":{counts}"#)
    });
    normalize(&text)
}

/// Every compaction capsule Go or Rust returned opens to the summary the scenario's
/// upstream produced.
fn check_capsules(name: &str, text: &str, summary: Option<&str>) {
    let capsules = regex::Regex::new(r"cpa-ag-compact-v1:[A-Za-z0-9_-]+").unwrap();
    for capsule in capsules.find_iter(text) {
        assert_eq!(
            Some(compaction::unseal(capsule.as_str()).unwrap().as_str()),
            summary,
            "{name}: capsule"
        );
    }
}

#[tokio::test]
async fn go_reference_scenarios() {
    crate::registry::install_overlay(Some(Arc::new(WebSearchModels)));
    // The v8.0.35 set re-records, under the same name, base scenarios whose output it
    // changed (v8_0_35.go); those replay there instead.
    let newer: Value = serde_json::from_str(include_str!("../../tests/fixtures/antigravity_v8_0_35_go.json")).unwrap();
    let rerecorded: Vec<&Value> = newer["executor"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| &s["name"])
        .collect();
    let current: Vec<Value> = scenarios()
        .iter()
        .filter(|s| !rerecorded.contains(&&s["name"]))
        .cloned()
        .collect();
    let ran = replay_go_scenarios(&current).await;
    assert!(ran >= 49, "fixture lost scenarios: {ran}");
}

/// The scenarios recorded from Go v8.0.27 for the behaviour ported from it.
#[tokio::test]
async fn go_v8_0_27_scenarios() {
    let fixture: Value =
        serde_json::from_str(include_str!("../../tests/fixtures/antigravity_v8_0_27_go.json")).unwrap();
    assert_eq!(fixture["go"], "v8.0.27");
    let scenarios = fixture["executor"].as_array().unwrap();
    assert_eq!(replay_go_scenarios(scenarios).await, scenarios.len());
}

/// The scenarios recorded from Go v8.0.35 for the behaviour ported from it.
#[tokio::test]
async fn go_v8_0_35_scenarios() {
    let raw = include_str!("../../tests/fixtures/antigravity_v8_0_35_go.json");
    // Pin the recorded version separately because replay masks it.
    let hub = regex::Regex::new(r"antigravity/hub/([0-9.]+) darwin/arm64").unwrap();
    let versions: std::collections::BTreeSet<&str> =
        hub.captures_iter(raw).map(|c| c.get(1).unwrap().as_str()).collect();
    assert_eq!(versions.into_iter().collect::<Vec<_>>(), ["2.23.0"]);
    let fixture: Value = serde_json::from_str(raw).unwrap();
    assert_eq!(fixture["go"], "v8.0.35");
    let scenarios = fixture["executor"].as_array().unwrap();
    assert_eq!(replay_go_scenarios(scenarios).await, scenarios.len());
}

/// In these scenarios a Claude client receives the Claude model's signature as the upstream sent it (`RULED_SIGNATURE.1`), where Go hands it the
/// single-layer decoding (`.0`). They expect Go's client bytes with that value restored; every
/// other byte still comes from Go.
const RULED: &[&str] = &[
    "claude_model_execute",
    "claude_client_claude_model_empty_signature",
    "claude_stream_claude_model",
    "credits_claude_execute",
];
const RULED_SIGNATURE: (&str, &str) = (
    "EqsCkwIBGAIiQHfake-claude-signature-for-antigravity-tests",
    "RXFzQ2t3SUJHQUlpUUhmYWtlLWNsYXVkZS1zaWduYXR1cmUtZm9yLWFudGlncmF2aXR5LXRlc3Rz",
);

/// Go's client bytes for scenario `name`, with the signature as the upstream sent it.
fn ruled(name: &str, go: &str) -> String {
    if !RULED.contains(&name) || go == "<none>" || go.is_empty() {
        return go.to_owned();
    }
    assert!(
        go.contains(RULED_SIGNATURE.0),
        "{name}: no longer differs from Go; remove it from RULED"
    );
    go.replace(RULED_SIGNATURE.0, RULED_SIGNATURE.1)
}

type CollectedError = Option<(u16, String, Option<Duration>)>;
type CollectedResponse = (Option<String>, Vec<u8>, CollectedError);

/// Executes one request and collects its buffered or streamed response and error.
async fn execute_and_collect(
    executor: &AntigravityExecutor,
    cred: &Credential,
    req: ExecRequest,
    cfg: &Config,
    cancel_when_idle: bool,
) -> CollectedResponse {
    let (mut output, mut streamed, mut error) = (None, Vec::new(), None);
    match executor.execute_reported(cred, req, cfg).await {
        Err(e) => error = Some((e.status, String::from_utf8_lossy(&e.body).into_owned(), e.retry_after)),
        Ok(response) => match response.body {
            ResponseBody::Buffered(bytes) => output = Some(String::from_utf8(bytes.to_vec()).unwrap()),
            ResponseBody::Stream(mut stream) => loop {
                // `cancel_when_idle`: the client goes away once nothing arrives.
                let next = if cancel_when_idle {
                    match tokio::time::timeout(std::time::Duration::from_millis(200), stream.next()).await {
                        Ok(next) => next,
                        Err(_) => break,
                    }
                } else {
                    stream.next().await
                };
                match next {
                    Some(Ok(bytes)) => streamed.extend_from_slice(&bytes),
                    Some(Err(e)) => {
                        error = Some((e.status, String::from_utf8_lossy(&e.body).into_owned(), e.retry_after))
                    }
                    None => break,
                }
            },
        },
    }
    (output, streamed, error)
}

fn check_response(
    name: &str,
    s: &Value,
    client: Format,
    (output, streamed, error): &CollectedResponse,
    want_error: Option<&serde_json::Map<String, Value>>,
    run: std::ops::RangeInclusive<u64>,
) {
    let output = output.as_deref();
    // Go's status 0 is an error without a status code (a scanner error); Rust
    // errors always carry one, so only the message is compared.
    let go_status = |e: &serde_json::Map<String, Value>| e["status"].as_u64().unwrap() as u16;
    assert_eq!(
        error.as_ref().map(|(status, message, _)| {
            let status = if want_error.is_some_and(|e| go_status(e) == 0) {
                0
            } else {
                *status
            };
            (status, normalize(message))
        }),
        want_error.map(|e| { (go_status(e), normalize(e["message"].as_str().unwrap())) }),
        "{name}: error"
    );
    if let Some(want) = want_error.and_then(|e| e.get("retry_after_ms")).and_then(Value::as_u64) {
        let got = error.as_ref().and_then(|e| e.2).map(|d| d.as_millis() as u64);
        if error.as_ref().is_some_and(|e| e.1.contains("short cooldown")) {
            // The fixture opens a 30 s cooldown; no manual time has elapsed.
            assert_eq!(got, Some(30_000), "{name}: cooldown remaining");
        } else {
            assert_eq!(got, Some(want), "{name}: retry after");
        }
    }
    // Go writes 0 for an answer without a creation time; Rust writes the present time.
    let present = |go: String, got: &str| {
        if go.contains(r#""created":0,"#) {
            for rest in got.split(r#""created":"#).skip(1) {
                let time = rest.split(|c: char| !c.is_ascii_digit()).next().unwrap();
                assert!(run.contains(&time.parse().unwrap()), "{name}: created {time}");
            }
        }
        go.replace(r#""created":0,"#, r#""created":<unix>,"#)
    };
    assert_same(
        name,
        "output",
        &answered(output.unwrap_or("<none>")),
        &present(
            answered(&ruled(name, s["output"].as_str().unwrap_or("<none>"))),
            output.unwrap_or_default(),
        ),
    );
    // The response ingress consumes SSE even when the client asks for JSON.
    let want_stream = client_bytes(client, false, s["chunks"].as_array().map_or(&[][..], Vec::as_slice));
    assert_same(
        name,
        "stream",
        &answered(&String::from_utf8_lossy(streamed)),
        &present(
            answered(&ruled(name, &String::from_utf8_lossy(&want_stream))),
            &String::from_utf8_lossy(streamed),
        ),
    );
    let summary = match name {
        "compaction_alt_compact" => Some("The summary."),
        "compaction_trigger_stream" => Some("Stream summary."),
        _ => None,
    };
    let (got_stream, go_stream) = (String::from_utf8_lossy(streamed), String::from_utf8_lossy(&want_stream));
    for text in [output, s["output"].as_str(), Some(&got_stream), Some(&go_stream)] {
        check_capsules(name, text.unwrap_or_default(), summary);
    }
}

#[path = "../../tests/fixtures/antigravity_limits.rs"]
mod limits;

fn request_without_recorded_limit(name: &str, wire: &str) -> String {
    let Some(limit) = limits::recorded_limit(name) else {
        return wire.to_owned();
    };
    let (head, body) = wire.split_once("\r\n\r\n").unwrap();
    let mut stripped = body.as_bytes().to_vec();
    let path = "request.generationConfig.maxOutputTokens";
    assert_eq!(gj::get(&stripped, path).int(), limit, "{name}");
    assert!(gj::delete(&mut stripped, path));
    let head = head.replace(
        &format!("Content-Length: {}\r\n", body.len()),
        &format!("Content-Length: {}\r\n", stripped.len()),
    );
    format!("{head}\r\n\r\n{}", String::from_utf8(stripped).unwrap())
}

fn check_request(name: &str, s: &Value, mock: &Mock, reports: &UsageReports, cred: &Credential) -> Option<String> {
    let wire = mock.request();
    assert_same(
        name,
        "upstream request",
        &normalize(&request_without_recorded_limit(
            name,
            wire.as_deref().unwrap_or("<none>"),
        )),
        &normalize(s["request"].as_str().unwrap_or("<none>")),
    );
    reports.check(s);
    if let Some(key) = s["replay_key"].as_str() {
        let got: Vec<String> = crate::cache::replay_get(s["model"].as_str().unwrap(), key)
            .unwrap_or_default()
            .into_iter()
            .map(|item| String::from_utf8(item).unwrap())
            .collect();
        let want: Vec<&str> = s["replay"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(got, want, "{name}: replay ledger");
    }
    if let Some(want) = s.get("credits_hint").filter(|h| !h.is_null()) {
        let got = credits::hint(&cred.id).unwrap_or_default();
        assert_eq!(
            (got.known, got.available),
            (want["known"].as_bool().unwrap(), want["available"].as_bool().unwrap(),),
            "{name}: credits hint"
        );
    }
    wire
}

/// Normalizes and checks the captured upstream attempt, returning the remaining events.
fn check_capture_events(
    name: &str,
    s: &Value,
    wire: Option<&str>,
    captures: &Captures,
    want_error: Option<&serde_json::Map<String, Value>>,
) -> std::collections::VecDeque<Captured> {
    let mut events: std::collections::VecDeque<Captured> = captures.events().into();
    if let Some(wire) = wire {
        let lines = wire.starts_with("POST /v1internal:streamGenerateContent");
        let email = s["metadata"]["email"].as_str().unwrap_or_default();
        let normalized_wire = normalize(wire);
        // The capture holds the request ID the Rust executor drew; compare its shape.
        let mut normalized_events: std::collections::VecDeque<Captured> = events
            .drain(..)
            .map(|event| match event {
                Captured::Request {
                    url,
                    headers,
                    body,
                    provider,
                    auth_id,
                    auth_type,
                    auth_value,
                } => Captured::Request {
                    url,
                    headers: headers.into_iter().map(|(n, v)| (n, normalize(&v))).collect(),
                    body: normalize(&String::from_utf8_lossy(&body)).into_bytes(),
                    provider,
                    auth_id,
                    auth_type,
                    auth_value,
                },
                other => other,
            })
            .collect();
        check_attempt(
            name,
            &mut normalized_events,
            &normalized_wire,
            Some(&s["upstream"]),
            lines,
            PROVIDER,
            Some(("oauth", email)),
        );
        // An error inside a 2xx stream that was read whole (a backend error object):
        // Go's RecordAPIResponseError of it. An apply_patch failure is not captured.
        let streamed_ok = s["upstream"]["status"]
            .as_u64()
            .is_some_and(|s| (200..300).contains(&s))
            && s["upstream"]["missing"].as_u64().unwrap_or(0) == 0;
        let backend = |e: &&serde_json::Map<String, Value>| e["message"] != crate::xlate::APPLY_PATCH_UPSTREAM_ERROR;
        if let Some(want) = want_error.filter(|_| streamed_ok).filter(backend) {
            match normalized_events.pop_front() {
                Some(Captured::Error(text)) => {
                    assert_eq!(text, want["message"].as_str().unwrap(), "{name}: capture")
                }
                other => panic!("{name}: expected the stream error capture, got {other:?}"),
            }
        }
        events = normalized_events;
    }
    events
}

/// Replays `scenarios` in order on one executor; returns how many ran.
async fn replay_go_scenarios(scenarios: &[Value]) -> usize {
    // Keep the shared cooldown fixed while unrelated fixture requests run.
    let executor = AntigravityExecutor {
        cooldown_now: Some(Instant::now()),
        ..Default::default()
    };
    let mut ran = 0;
    for s in scenarios {
        let name = s["name"].as_str().unwrap();
        // No client speaks Interactions to Antigravity.
        if s.get("scripted").is_some_and(|v| !v.is_null()) || s["source"] == "interactions" {
            continue;
        }
        let mock = Mock::start(&s["upstream"]).await;
        let addr = mock.addr().to_owned();
        let cfg = Config::parse(s["config"].as_str().unwrap_or_default()).unwrap();
        let mut cred = credential(s, &addr);
        if s["known_credits"] == true {
            credits::set_hint(
                &cred.id,
                credits::Hint {
                    known: true,
                    available: true,
                },
            );
        }
        if s["credits"] == true {
            cred = credits::request_on(&cred);
        }
        let mut req = request(s);
        let reports = Arc::new(UsageReports::default());
        let captures = Arc::new(Captures::default());
        req.usage = reports.sink().with_capture(captures.sink());
        let client = req.response_format;
        let start = crate::codec::unix_now();
        let response = execute_and_collect(&executor, &cred, req, &cfg, s["cancel_when_idle"] == true).await;
        let run = start..=crate::codec::unix_now();
        let want_error = s["error"].as_object();
        check_response(name, s, client, &response, want_error, run);
        let wire = check_request(name, s, &mock, &reports, &cred);
        let mut events = check_capture_events(name, s, wire.as_deref(), &captures, want_error);
        crate::gemini::tests::check_refused_capture(name, s, &mut events);
        assert!(events.is_empty(), "{name}: extra captures {events:?}");
        ran += 1;
    }
    ran
}
