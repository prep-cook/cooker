use super::*;

/// Every compaction capsule Go or Rust returned opens to the summary the scenario's
/// upstream produced.
fn check_capsules(name: &str, text: &str, summary: &str) {
    let capsules = regex::Regex::new(r"cpa-ag-compact-v1:[A-Za-z0-9_-]+").unwrap();
    for capsule in capsules.find_iter(text) {
        assert_eq!(
            compaction::unseal(capsule.as_str()).as_deref(),
            Ok(summary),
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
    // normalize masks the hub version; Go's never-fetched default is its fallback (8fb633c9).
    let hub = regex::Regex::new(r"antigravity/hub/([0-9.]+) darwin/arm64").unwrap();
    let versions: std::collections::BTreeSet<&str> =
        hub.captures_iter(raw).map(|c| c.get(1).unwrap().as_str()).collect();
    assert_eq!(
        versions.into_iter().collect::<Vec<_>>(),
        [crate::antigravity_version::FALLBACK_VERSION]
    );
    let fixture: Value = serde_json::from_str(raw).unwrap();
    assert_eq!(fixture["go"], "v8.0.35");
    let scenarios = fixture["executor"].as_array().unwrap();
    assert_eq!(replay_go_scenarios(scenarios).await, scenarios.len());
}

/// Go v8.0.27 (4e4dede4): a payload split over stream lines is joined before its served
/// model is observed, so the usage record names the model Go's record names; no part of
/// it is read as a usage line.
#[tokio::test]
async fn a_split_payload_reports_its_served_model() {
    #[derive(Default)]
    struct Seen {
        lines: std::sync::Mutex<Vec<Vec<u8>>>,
        models: std::sync::Mutex<Vec<Vec<u8>>>,
    }
    impl crate::exec::UsageObserver for Seen {
        fn response_body(&self, _: Format, _: &[u8]) {}
        fn response_line(&self, _: Format, line: &[u8]) {
            self.lines.lock().unwrap().push(line.to_vec());
        }
        fn request(&self, _: Format, _: &[u8]) {}
        fn response_model_line(&self, line: &[u8]) {
            self.models.lock().unwrap().push(line.to_vec());
        }
    }
    let fixture: Value =
        serde_json::from_str(include_str!("../../tests/fixtures/antigravity_v8_0_27_go.json")).unwrap();
    let s = fixture["executor"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "stream_split_payload_gemini")
        .unwrap();
    let mock = Mock::start(&s["upstream"]).await;
    let mut req = request(s);
    let seen = Arc::new(Seen::default());
    req.usage = crate::exec::UsageSink::new(seen.clone());
    let response = AntigravityExecutor::default()
        .execute(&credential(s, mock.addr()), req, &Config::default())
        .await
        .unwrap();
    let ResponseBody::Stream(mut stream) = response.body else {
        panic!("a stream")
    };
    while let Some(item) = stream.next().await {
        item.unwrap();
    }
    let models = seen.models.lock().unwrap().clone();
    assert_eq!(models.len(), 1, "one joined payload");
    assert_eq!(
        gj::get(&models[0], "response.modelVersion").str(),
        s["usage"]["response_model"].as_str().unwrap()
    );
    assert!(
        seen.lines
            .lock()
            .unwrap()
            .iter()
            .all(|l| !l.windows(7).any(|w| w == b"joined\"")),
        "no part of the joined payload is a usage line"
    );
}

/// Settled 68 (docs/OPEN-QUESTIONS.md): in these scenarios a Claude client receives the Claude
/// model's signature as the upstream sent it (`RULED_SIGNATURE.1`), where Go hands it the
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

/// Go's client bytes for scenario `name`, with Settled 68 applied.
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
    match executor.execute(cred, req, cfg).await {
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
    (client, alt): (Format, bool),
    (output, streamed, error): &CollectedResponse,
    want_error: Option<&serde_json::Map<String, Value>>,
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
    assert_same(
        name,
        "output",
        &normalize(output.unwrap_or("<none>")),
        &normalize(&ruled(name, s["output"].as_str().unwrap_or("<none>"))),
    );
    let want_stream = client_bytes(client, alt, s["chunks"].as_array().map_or(&[][..], Vec::as_slice));
    assert_same(
        name,
        "stream",
        &normalize(&String::from_utf8_lossy(streamed)),
        &normalize(&ruled(name, &String::from_utf8_lossy(&want_stream))),
    );
    let summary =
        compaction::summary_text(s["upstream"]["body"].as_str().unwrap_or_default().as_bytes()).unwrap_or_default();
    let (got_stream, go_stream) = (String::from_utf8_lossy(streamed), String::from_utf8_lossy(&want_stream));
    for text in [output, s["output"].as_str(), Some(&got_stream), Some(&go_stream)] {
        check_capsules(name, text.unwrap_or_default(), &summary);
    }
}

fn check_request(name: &str, s: &Value, mock: &Mock, reports: &UsageReports, cred: &Credential) -> Option<String> {
    let wire = mock.request();
    assert_same(
        name,
        "upstream request",
        &normalize(wire.as_deref().unwrap_or("<none>")),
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
            (got.known, got.available, got.credit_amount, got.min_credit_amount),
            (
                want["known"].as_bool().unwrap(),
                want["available"].as_bool().unwrap(),
                want["credit_amount"].as_f64().unwrap(),
                want["min_credit_amount"].as_f64().unwrap()
            ),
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
        if s.get("scripted").is_some_and(|v| !v.is_null()) {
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
                    ..credits::Hint::default()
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
        let (client, alt) = (req.response_format, req.alt.as_deref().is_some_and(|a| !a.is_empty()));
        let response = execute_and_collect(&executor, &cred, req, &cfg, s["cancel_when_idle"] == true).await;
        let want_error = s["error"].as_object();
        check_response(name, s, (client, alt), &response, want_error);
        let wire = check_request(name, s, &mock, &reports, &cred);
        let mut events = check_capture_events(name, s, wire.as_deref(), &captures, want_error);
        crate::gemini::tests::check_refused_capture(name, s, &mut events);
        assert!(events.is_empty(), "{name}: extra captures {events:?}");
        ran += 1;
    }
    ran
}
