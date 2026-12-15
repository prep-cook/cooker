// Source: prep-cook/cooker 546ca49d crates/ck-exec/src/gemini_tests.rs
//! Differential tests against `tests/fixtures/gemini_go.json`, produced by the real Go
//! Gemini and Interactions executors (tests/reference/gemini). Each scenario replays the
//! scripted upstream answer to the Rust executor and compares the raw upstream request,
//! the output, the client stream bytes and errors. Unsupported effort expectations follow
//! the 2026-11-15 owner ruling instead of Go's rejection.

use std::sync::{Arc, Mutex};

use crate::exec::Caller;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use super::*;

#[path = "gemini_tests/contracts.rs"]
mod contracts;
#[path = "gemini_tests/fixtures.rs"]
mod fixtures;

use crate::{gemini_payload as payload, gemini_stream as sse};
pub(crate) use fixtures::Mock;
use fixtures::{credential, fixture, request};

/// The model info Go's conductor bound for the scenario (the fixture's `resolved`).
pub(crate) fn resolved_model(s: &Value) -> Option<crate::exec::ResolvedModel> {
    let record = s.get("resolved").filter(|r| !r.is_null())?;
    let mut raw = record["info"].as_object().unwrap().clone();
    for flag in ["is_compat", "user_defined", "support_configuration_update"] {
        if record[flag].as_bool() == Some(true) {
            raw.insert(flag.into(), Value::Bool(true));
        }
    }
    Some(crate::exec::ResolvedModel {
        info: crate::registry::ModelInfo::from_raw(raw).unwrap(),
        source: crate::exec::ResolvedSource::ApiKey,
    })
}

/// What an executor reported to its usage sink: the reasoning effort of the last
/// translated request (Go `SetTranslatedReasoningEffort`) and how many response reports
/// arrived. Token and response-model parity is checked through the router against Go's
/// published records (ck-server tests/gemini_routes.rs `usage_records_match_go`).
#[derive(Default)]
pub(crate) struct UsageReports {
    effort: Mutex<Option<String>>,
    responses: Mutex<usize>,
    /// A failure the executor published itself: status, body and whether it carries
    /// the usage seen so far.
    failure: Mutex<Option<(u16, String, bool)>>,
    /// The executor type and model of an executor the attempt was handed to.
    pub(crate) delegated: Mutex<Option<(String, String)>>,
}

impl UsageReports {
    pub(crate) fn sink(self: &Arc<Self>) -> crate::exec::UsageSink {
        crate::exec::UsageSink::new(self.clone())
    }

    /// Checks the reports against the record Go's reporter published (the fixture's
    /// `usage`): Go's record keeps an empty effort unless the executor set one.
    pub(crate) fn check(&self, s: &Value) {
        let name = s["name"].as_str().unwrap();
        let effort = self.effort.lock().unwrap().clone().unwrap_or_default();
        match s.get("usage").filter(|u| !u.is_null()) {
            Some(want) => assert_eq!(
                effort,
                want["reasoning_effort"].as_str().unwrap(),
                "{name}: reasoning effort"
            ),
            // No record: Go failed before its reporter existed, so nothing was sent.
            None => assert_eq!(*self.responses.lock().unwrap(), 0, "{name}: no reporter in Go"),
        }
        // A client that went away mid-stream: Go's record failed with the executor's
        // error, or succeeded, which Rust leaves to the server's end-of-attempt record.
        // Every such upstream reports usage before the drop, so Go's failure carries
        // tokens exactly when it keeps the usage seen so far. The same holds for a Claude
        // stream that ends without a finish reason (4f2e5270).
        if s["cancel_when_idle"] == true || s["error"]["message"] == "upstream stream closed before finishReason" {
            let usage = &s["usage"];
            let want = (usage["failed"] == true).then(|| {
                (
                    usage["fail_status"].as_u64().unwrap() as u16,
                    usage["fail_body"].as_str().unwrap().to_owned(),
                    usage["total_tokens"].as_u64().unwrap() > 0,
                )
            });
            assert_eq!(*self.failure.lock().unwrap(), want, "{name}: executor failure");
        }
    }
}

impl crate::exec::UsageObserver for UsageReports {
    fn publish_failure(&self, status: u16, body: &str) {
        self.failure
            .lock()
            .unwrap()
            .get_or_insert((status, body.to_owned(), false));
    }

    fn publish_failure_with_usage(&self, status: u16, body: &str) {
        self.failure
            .lock()
            .unwrap()
            .get_or_insert((status, body.to_owned(), true));
    }

    fn response_body(&self, _: Format, _: &[u8]) {
        *self.responses.lock().unwrap() += 1;
    }

    fn response_line(&self, _: Format, _: &[u8]) {
        *self.responses.lock().unwrap() += 1;
    }

    fn request(&self, format: Format, payload: &[u8]) {
        let effort = crate::thinking::extract_translated_reasoning_effort(payload, format.as_str());
        *self.effort.lock().unwrap() = Some(effort);
    }

    fn delegated_executor(&self, executor_type: &str, model: &str) {
        *self.delegated.lock().unwrap() = Some((executor_type.to_owned(), model.to_owned()));
    }
}

/// Go logs a request its transport then refuses (no host, or a scheme other than http
/// and https), then the error; a URL `http.NewRequest` rejects is not logged at all. A
/// Claude stream that ends without a finish reason (4f2e5270) logs its 502 after the
/// response.
pub(crate) fn check_refused_capture(name: &str, s: &Value, events: &mut std::collections::VecDeque<Captured>) {
    if s["error"]["message"] == "upstream stream closed before finishReason" {
        assert_eq!(
            events.pop_front(),
            Some(Captured::Error("upstream stream closed before finishReason".into())),
            "{name}: truncation error capture"
        );
        return;
    }
    let Some(message) = s["error"]["message"]
        .as_str()
        .filter(|m| m.ends_with("http: no Host in request URL") || m.contains("\": unsupported protocol scheme \""))
    else {
        return;
    };
    // The error names the URL redacted; the request capture holds it as sent.
    let url = message.split('"').nth(1).unwrap();
    assert!(
        matches!(events.pop_front(), Some(Captured::Request { url: u, .. }) if crate::redact::url(&u) == url),
        "{name}: refused request capture"
    );
    assert_eq!(
        events.pop_front(),
        Some(Captured::Error(message.to_owned())),
        "{name}: refused error capture"
    );
}

/// Upstream capture events (crate::exec::CaptureEvent) as an executor recorded them.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Captured {
    Request {
        url: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
        provider: String,
        auth_id: String,
        auth_type: String,
        auth_value: String,
    },
    Metadata(u16),
    Chunk(Vec<u8>),
    Error(String),
}

#[derive(Default)]
pub(crate) struct Captures(Mutex<Vec<Captured>>);

impl Captures {
    pub(crate) fn sink(self: &Arc<Self>) -> crate::exec::CaptureSink {
        crate::exec::CaptureSink::new(self.clone())
    }

    pub(crate) fn events(&self) -> Vec<Captured> {
        self.0.lock().unwrap().clone()
    }
}

impl crate::exec::CaptureObserver for Captures {
    fn record(&self, event: crate::exec::CaptureEvent<'_>) {
        use crate::exec::CaptureEvent as E;
        let captured = match event {
            E::Request(r) => {
                assert_eq!(r.method, "POST");
                Captured::Request {
                    url: r.url.into(),
                    headers: r.headers.to_vec(),
                    body: r.body.to_vec(),
                    provider: r.provider.into(),
                    auth_id: r.auth_id.into(),
                    auth_type: r.auth_type.into(),
                    auth_value: r.auth_value.into(),
                }
            }
            E::ResponseMetadata(status, _) => Captured::Metadata(status),
            E::ResponseChunk(chunk) => Captured::Chunk(chunk.to_vec()),
            E::ResponseError(error) => Captured::Error(error.into()),
            other => panic!(
                "unexpected websocket capture {}",
                matches!(other, E::WebsocketRequest(_))
            ),
        };
        self.0.lock().unwrap().push(captured);
    }
}

/// bufio.ScanLines.
fn scan_lines(body: &[u8]) -> Vec<Vec<u8>> {
    let body = body.strip_suffix(b"\n").unwrap_or(body);
    if body.is_empty() {
        return Vec::new();
    }
    body.split(|b| *b == b'\n')
        .map(|l| l.strip_suffix(b"\r").unwrap_or(l).to_vec())
        .collect()
}

/// Checks the capture of one physical upstream attempt against the raw request Go's
/// executor sent (`wire`, from the fixture) and the reply it got. Go logs
/// `httpReq.Header` before the transport adds `User-Agent`, `Accept-Encoding`,
/// `Content-Length` and `Host`; so the captured headers must be the wire headers less
/// exactly those additions. Then the reply's status, and its body: whole for buffered
/// reads, one chunk per scanner line for streams (the fixtures read every stream to
/// its end).
pub(crate) fn check_attempt(
    name: &str,
    events: &mut std::collections::VecDeque<Captured>,
    wire: &str,
    reply: Option<&Value>,
    lines: bool,
    provider: &str,
    account: Option<(&str, &str)>,
) {
    let Some(Captured::Request {
        url,
        headers,
        body,
        provider: got_provider,
        auth_type,
        auth_value,
        ..
    }) = events.pop_front()
    else {
        panic!("{name}: no request capture");
    };
    let (head, wire_body) = wire.split_once("\r\n\r\n").or_else(|| wire.split_once("\n\n")).unwrap();
    let mut head_lines = head.lines();
    let request_line = head_lines.next().unwrap();
    let target = request_line.split(' ').nth(1).unwrap();
    assert!(
        url.ends_with(target.trim_start_matches("UPSTREAM")),
        "{name}: url {url} for {target}"
    );
    assert_eq!(String::from_utf8_lossy(&body), wire_body, "{name}: request body");
    assert_eq!(got_provider, provider, "{name}: provider");
    let wire_headers: Vec<(String, String)> = head_lines
        .filter_map(|l| l.split_once(": "))
        .map(|(n, v)| (n.to_ascii_lowercase(), v.to_owned()))
        .collect();
    for (n, v) in &headers {
        if n.eq_ignore_ascii_case("host") {
            continue;
        }
        assert!(
            wire_headers.contains(&(n.to_ascii_lowercase(), v.clone())),
            "{name}: captured {n}: {v} was not sent"
        );
    }
    for (n, v) in &wire_headers {
        let captured = headers.iter().any(|(cn, cv)| cn.eq_ignore_ascii_case(n) && cv == v);
        assert!(
            captured || matches!(n.as_str(), "host" | "user-agent" | "accept-encoding" | "content-length"),
            "{name}: sent {n}: {v} without capture"
        );
    }
    if let Some(account) = account {
        assert_eq!((auth_type.as_str(), auth_value.as_str()), account, "{name}: account");
    }
    let Some(reply) = reply else {
        return;
    };
    let status = reply["status"].as_u64().unwrap() as u16;
    match events.pop_front() {
        Some(Captured::Metadata(got)) => assert_eq!(got, status, "{name}: response status"),
        other => panic!("{name}: expected response metadata, got {other:?}"),
    }
    let reply_body = reply["body"].as_str().unwrap_or_default().as_bytes();
    let mut chunks = Vec::new();
    while let Some(Captured::Chunk(_)) = events.front() {
        let Some(Captured::Chunk(chunk)) = events.pop_front() else {
            unreachable!()
        };
        chunks.push(chunk);
    }
    if lines && (200..300).contains(&status) {
        let text = |v: &[Vec<u8>]| {
            v.iter()
                .map(|c| String::from_utf8_lossy(c).into_owned())
                .collect::<Vec<_>>()
        };
        // Each scanned line is recorded with its newline.
        let lines: Vec<_> = scan_lines(reply_body)
            .into_iter()
            .map(|line| [line, b"\n".to_vec()].concat())
            .collect();
        assert_eq!(text(&chunks), text(&lines), "{name}: stream chunks");
    } else {
        assert_eq!(chunks, vec![reply_body.to_vec()], "{name}: response body");
    }
    // A client gone mid-read: Go records the canceled read when it fails the attempt
    // with it (UsageReports::check compares that failure).
    if reply["stall"] == true {
        if let Some(Captured::Error(text)) = events.front() {
            assert_eq!(text, "context canceled", "{name}: response error");
            events.pop_front();
        }
    // A reply cut short (`missing` bytes): Go's RecordAPIResponseError of the scanner.
    } else if reply["missing"].as_u64().unwrap_or(0) > 0 {
        match events.pop_front() {
            Some(Captured::Error(text)) => assert_eq!(text, "unexpected EOF", "{name}: response error"),
            other => panic!("{name}: expected the read error, got {other:?}"),
        }
    }
}

/// The bytes Go's route handler writes for the executor's stream chunks, written out
/// from the handlers rather than taken from the Rust framer. Empty chunks never reach a
/// handler (handlers_stream.go). The Responses route's terminal tracking and the Gemini
/// route's keep-alives belong to the server, so this stops at each chunk's framing.
pub(crate) fn client_bytes(client: Format, alt: bool, chunks: &[Value]) -> Vec<u8> {
    let mut out = Vec::new();
    for chunk in chunks {
        let chunk = chunk.as_str().unwrap().as_bytes();
        if chunk.is_empty() {
            continue;
        }
        match client {
            // gemini_handlers.go: `data: ` + chunk + `\n\n`, or the chunk with an alt.
            Format::Gemini if alt => out.extend_from_slice(chunk),
            // openai_handlers.go: fmt.Fprintf("data: %s\n\n").
            Format::Gemini | Format::OpenAI => {
                out.extend_from_slice(b"data: ");
                out.extend_from_slice(chunk);
                out.extend_from_slice(b"\n\n");
            }
            // interactions_handlers.go WriteChunk.
            Format::Interactions => {
                let trimmed = crate::gostr::trim_space(chunk);
                if !(trimmed.starts_with(b"event:") || trimmed.starts_with(b"data:")) {
                    out.extend_from_slice(b"data: ");
                }
                out.extend_from_slice(chunk);
                if !chunk.ends_with(b"\n\n") {
                    out.extend_from_slice(b"\n\n");
                }
            }
            // responsesSSEFramer for complete events: the event and its blank line.
            Format::OpenAIResponse => {
                out.extend_from_slice(chunk);
                if !chunk.ends_with(b"\n\n") {
                    out.extend_from_slice(b"\n\n");
                }
            }
            // code_handlers.go: the chunk as is.
            _ => out.extend_from_slice(chunk),
        }
    }
    out
}

/// Translator registrations a scenario needs that Rust does not have yet.
fn missing(s: &Value) -> Vec<String> {
    let parse = |entry: &str| {
        let (client, upstream) = entry.split_once("->").unwrap();
        (Format::parse(client).unwrap(), Format::parse(upstream).unwrap())
    };
    s["needs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|need| match need.split_once(':') {
            Some(("pair", pair)) => {
                let (c, u) = parse(pair);
                crate::xlate::pair(c, u).is_none()
            }
            Some(("token_count", pair)) => {
                let (c, u) = parse(pair);
                crate::xlate::token_count(c, u).is_none()
            }
            _ => panic!("unknown need {need}"),
        })
        .map(str::to_owned)
        .collect()
}

/// Go v8.0.35 (f62d4d28) dropped `gemini-3.7-flash`: with no registry entry
/// `capGeminiMaxOutputTokens` leaves the request's limit alone, while the
/// `gemini-3.8-flash` the historical golden now uses is capped at its completion limit.
#[test]
fn a_removed_model_has_no_output_cap() {
    let body = br#"{"generationConfig":{"maxOutputTokens":70000}}"#.to_vec();
    assert_eq!(payload::cap_max_output_tokens(body.clone(), "gemini-3.7-flash"), body);
    assert_eq!(
        payload::cap_max_output_tokens(body, "gemini-3.8-flash"),
        br#"{"generationConfig":{"maxOutputTokens":65536}}"#
    );
}

#[tokio::test]
async fn go_reference_scenarios() {
    let scenarios = fixture()["scenarios"].as_array().unwrap();
    assert!(scenarios.len() >= 60, "fixture lost scenarios");
    let executor = GeminiExecutor::default();
    let mut ran = 0;
    let mut skipped = Vec::new();
    let ids = regex::Regex::new(r"interaction_[0-9]{16,20}").unwrap();
    let stamps = regex::Regex::new(r#"\"(created|updated)\":\"[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9:]{8}Z\""#).unwrap();
    // Interactions -> OpenAI chat stamps `created` with time.Now().Unix() (Go
    // openai_interactions_response.go); only 10-digit Unix times count as clock values.
    let unix = regex::Regex::new(r#"\"created\":1[0-9]{9}([,}])"#).unwrap();
    for s in scenarios {
        let name = s["name"].as_str().unwrap();
        // Recorded with 6fecc6e's catalog, where gemini-3.7-flash had a completion limit
        // and no output limit. Go v8.0.35 (f62d4d28) drops that model; gemini-3.8-flash
        // has the same limits and an ID of the same length, so the recorded bytes hold
        // with the name swapped.
        let swapped: Value;
        let s = if name == "gen_cap_uses_max_completion_tokens" {
            swapped = serde_json::from_str(&s.to_string().replace("gemini-3.7-flash", "gemini-3.8-flash")).unwrap();
            &swapped
        } else {
            s
        };
        let missing = missing(s);
        if !missing.is_empty() {
            skipped.push(format!("{name} ({})", missing.join(", ")));
            continue;
        }
        let mock = match s.get("upstream").filter(|u| !u.is_null()) {
            Some(up) => Some(Mock::start(up).await),
            None => None,
        };
        let addr = mock.as_ref().map_or("127.0.0.1:9".to_owned(), |m| m.addr().to_owned());
        let cfg = Config::parse(&s["config"].as_str().unwrap_or_default().replace("UPSTREAM", &addr)).unwrap();
        let cred = credential(s, &cfg, &addr);
        let mut req = request(s);
        let reports = Arc::new(UsageReports::default());
        let captures = Arc::new(Captures::default());
        req.usage = reports.sink().with_capture(captures.sink());
        let (client, alt) = (req.response_format, req.alt.as_deref().is_some_and(|a| !a.is_empty()));
        let mut output = None;
        let mut streamed = Vec::new();
        let mut error = None;
        match executor.execute(&cred, req, &cfg).await {
            Err(e) => error = Some((e.status, String::from_utf8_lossy(&e.body).into_owned())),
            Ok(response) => match response.body {
                ResponseBody::Buffered(bytes) => output = Some(String::from_utf8(bytes.to_vec()).unwrap()),
                ResponseBody::Stream(mut stream) => loop {
                    // `cancel_when_idle`: the client goes away once nothing arrives.
                    let next = if s["cancel_when_idle"] == true {
                        match tokio::time::timeout(std::time::Duration::from_millis(200), stream.next()).await {
                            Ok(next) => next,
                            Err(_) => break,
                        }
                    } else {
                        stream.next().await
                    };
                    match next {
                        Some(Ok(bytes)) => streamed.extend_from_slice(&bytes),
                        Some(Err(e)) => error = Some((e.status, String::from_utf8_lossy(&e.body).into_owned())),
                        None => break,
                    }
                },
            },
        }
        let want_error = s["error"].as_object().map(|e| {
            (
                e["status"].as_u64().unwrap() as u16,
                e["message"].as_str().unwrap().to_owned(),
            )
        });
        // Go's status 0 is an error without a status code (a scanner error); Rust errors
        // always carry one, so only the message is compared.
        let error = error.map(|(status, message)| match want_error {
            Some((0, _)) => (0, message),
            _ => (status, message),
        });
        assert_eq!(error, want_error, "{name}: error");
        // Go mints Interactions IDs from the wall clock (`interaction_<UnixNano>`); only
        // their shape can match a recorded fixture.
        // Their `created`/`updated` stamps are wall-clock RFC 3339 times as well.
        let norm = |text: &str| {
            let text = ids.replace_all(text, "interaction_<id>");
            let text = stamps.replace_all(&text, r#""$1":"<time>""#);
            unix.replace_all(&text, r#""created":<unix>$1"#).into_owned()
        };
        assert_eq!(
            output.as_deref().map(norm),
            s["output"].as_str().map(norm),
            "{name}: output"
        );
        let want_stream = client_bytes(client, alt, s["chunks"].as_array().map_or(&[][..], Vec::as_slice));
        assert_eq!(
            norm(&String::from_utf8_lossy(&streamed)),
            norm(&String::from_utf8_lossy(&want_stream)),
            "{name}: stream"
        );
        let request = mock.as_ref().and_then(Mock::request);
        let expected = s["request"].as_str().map(crate::openai_compat_usage::api_key_wire);
        assert_eq!(request, expected, "{name}: upstream request");
        reports.check(s);
        let mut events: std::collections::VecDeque<Captured> = captures.events().into();
        if let Some(wire) = expected.as_deref() {
            let provider = if s["provider"] == "gemini-interactions" {
                "gemini-interactions"
            } else {
                "gemini"
            };
            // Config keys are API-key accounts (Go AccountInfo); the attribute-only
            // credential has neither an API key nor OAuth metadata.
            let key = s["config_auth"].as_i64().unwrap() >= 0;
            let key_value = wire
                .lines()
                .find_map(|l| l.strip_prefix("X-Goog-Api-Key: "))
                .unwrap_or_default();
            let account = if key { ("api_key", key_value) } else { ("", "") };
            check_attempt(
                name,
                &mut events,
                wire,
                s.get("upstream"),
                s["op"] == "stream",
                provider,
                Some(account),
            );
        }
        check_refused_capture(name, s, &mut events);
        assert!(events.is_empty(), "{name}: extra captures {events:?}");
        ran += 1;
    }
    eprintln!("gemini scenarios: {ran} ran, {} wait for translators:", skipped.len());
    for name in &skipped {
        eprintln!("  {name}");
    }
    assert!(ran >= 45, "too few scenarios ran: {ran}");
}
