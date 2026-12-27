//! Usage records and request capture.

use super::*;
use crate::rawjson;

/// Records what the executor reports to the attempt's usage record.
#[derive(Default)]
struct Recorded(std::sync::Mutex<Vec<(&'static str, Format, String)>>);

impl crate::exec::UsageObserver for Recorded {
    fn response_body(&self, format: Format, body: &[u8]) {
        self.0
            .lock()
            .unwrap()
            .push(("body", format, String::from_utf8_lossy(body).into_owned()));
    }
    fn response_line(&self, format: Format, line: &[u8]) {
        self.0
            .lock()
            .unwrap()
            .push(("line", format, String::from_utf8_lossy(line).into_owned()));
    }
    fn request(&self, format: Format, payload: &[u8]) {
        self.0
            .lock()
            .unwrap()
            .push(("request", format, String::from_utf8_lossy(payload).into_owned()));
    }
}

/// Usage records see the upstream side, as Go's reporter does: the finalized request
/// (`SetTranslatedReasoningEffort` on the upstream body, c7b4d573) and every
/// upstream event in Codex format, or the compaction body in OpenAI Responses format,
/// whatever the client speaks. Expected payloads come from the Go fixture.
#[tokio::test]
async fn usage_records_see_upstream_payloads() {
    let executor = executor();
    for name in [
        "apikey_claude_not_compat",
        "oauth_nonstream_no_instructions_free_plan",
        "oauth_compact",
    ] {
        let case = GO["executor"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap();
        let mock = Mock::start().await;
        let compact = case["alt"] == "responses/compact";
        mock.script(
            if compact { "/responses/compact" } else { "/responses" },
            vec![reply(case)],
        );
        let credential = credential(case, &mock.url);
        let cfg = Config::parse(case["config"].as_str().filter(|s| !s.trim().is_empty()).unwrap_or("{}")).unwrap();
        let recorded = Arc::new(Recorded::default());
        let mut req = request(case);
        req.usage = crate::exec::UsageSink::new(recorded.clone());
        match executor.execute(&credential, req, &cfg).await.unwrap().body {
            ResponseBody::Stream(mut stream) => while stream.next().await.is_some() {},
            ResponseBody::Buffered(_) => {}
        }
        let reports = recorded.0.lock().unwrap().clone();
        let upstream_format = if compact { Format::OpenAIResponse } else { Format::Codex };
        let sent = case["upstream"]["body"].as_str().unwrap().to_owned();
        assert_eq!(
            reports[0],
            ("request", upstream_format, sent),
            "{name}: translated request"
        );
        let upstream = case["upstream_body"].as_str().unwrap();
        let expected: Vec<(&str, Format, String)> = if compact {
            vec![("body", Format::OpenAIResponse, upstream.to_owned())]
        } else {
            upstream
                .lines()
                .filter_map(|l| l.strip_prefix("data:"))
                .map(|d| ("line", Format::Codex, d.trim().to_owned()))
                .collect()
        };
        assert_eq!(reports[1..], expected[..], "{name}: upstream payloads");
    }
}

/// Go `Test*RecordsFinalizedPayloadOverrideReasoningEffort` (c7b4d573): a payload
/// override of `reasoning.effort` reaches both the upstream body and the usage record,
/// on the stream, non-stream and compact paths. The record reads the finalized body, the
/// bytes sent upstream, so an input ID that sanitation prefixes is recorded prefixed.
#[tokio::test]
async fn usage_records_the_payload_override_reasoning_effort() {
    let executor = executor();
    for (name, protocol) in [
        ("apikey_claude_not_compat", "codex"),
        ("oauth_nonstream_no_instructions_free_plan", "codex"),
        ("oauth_compact", "openai-response"),
    ] {
        let case = GO["executor"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap();
        let mock = Mock::start().await;
        let compact = case["alt"] == "responses/compact";
        mock.script(
            if compact { "/responses/compact" } else { "/responses" },
            vec![reply(case)],
        );
        let credential = credential(case, &mock.url);
        let cfg = Config::parse(&format!(
            "requests:\n  payload:\n    override:\n      - models:\n          - name: gpt-5.4\n            protocol: {protocol}\n        params:\n          reasoning.effort: high\n"
        ))
        .unwrap();
        let recorded = Arc::new(Recorded::default());
        let mut req = request(case);
        let body = String::from_utf8(req.body.to_vec()).unwrap().replace(
            r#"{"type":"message","role":"user""#,
            r#"{"type":"message","id":"abc","role":"user""#,
        );
        req.body = Bytes::from(body);
        req.usage = crate::exec::UsageSink::new(recorded.clone());
        match executor.execute(&credential, req, &cfg).await.unwrap().body {
            ResponseBody::Stream(mut stream) => while stream.next().await.is_some() {},
            ResponseBody::Buffered(_) => {}
        }
        let sent = String::from_utf8(mock.take().pop().unwrap().body.to_vec()).unwrap();
        assert_eq!(
            rawjson::get(&sent, "reasoning.effort").str(),
            "high",
            "{name}: upstream"
        );
        let reports = recorded.0.lock().unwrap().clone();
        assert_eq!(reports[0].0, "request", "{name}");
        assert_eq!(reports[0].2, sent, "{name}: the usage record reads the sent body");
    }
}

/// Go `Auth.AccountInfo` for the fixture credentials.
fn go_account(credential: &Credential) -> [String; 5] {
    let (kind, value) = match credential.attributes.get("api_key") {
        Some(key) => ("api_key", key.clone()),
        None => ("oauth", credential.str("email").unwrap_or_default().to_owned()),
    };
    [
        "codex".into(),
        credential.id.clone(),
        credential.label.clone(),
        kind.into(),
        value,
    ]
}

/// Scripts the case's upstream answer, behind its redirect when it has one.
fn script_case(mock: &Mock, case: &serde_json::Value, path: &str) {
    if let Some(redirect) = case["redirect"].as_u64() {
        let moved = format!("/moved{path}");
        mock.script(
            path,
            vec![Reply {
                status: redirect as u16,
                headers: vec![("location".into(), moved.clone())],
                body: String::new(),
            }],
        );
        mock.script(&moved, vec![reply(case)]);
    } else {
        mock.script(path, vec![reply(case)]);
    }
}

/// The request: Go's header map is what went out, less what the transport adds.
fn check_sent_request(name: &str, first: &Tap, sent: &Captured, target: &str, credential: &Credential) {
    let Tap::Request {
        url,
        method,
        headers,
        body,
        account,
    } = first
    else {
        panic!("{name}: first event {first:?}");
    };
    assert_eq!((url.as_str(), method.as_str()), (target, "POST"), "{name}");
    assert_eq!(body.as_bytes(), sent.body.as_ref(), "{name}: request body");
    assert_eq!(*account, go_account(credential), "{name}: account");
    let mut recorded: Vec<(String, String)> = headers.iter().map(|(k, v)| (k.go_lower(), v.clone())).collect();
    recorded.sort();
    let mut wire: Vec<(String, String)> = sent
        .headers
        .iter()
        .filter(|(k, _)| !matches!(k.as_str(), "host" | "content-length" | "accept-encoding"))
        .map(|(k, v)| (k.to_string(), v.to_str().unwrap().to_owned()))
        .collect();
    wire.sort();
    assert_eq!(recorded, wire, "{name}: request headers");
    assert!(
        headers.iter().all(|(k, _)| *k == crate::proxy::canonical_header(k)),
        "{name}: Go header spelling {headers:?}"
    );
}

/// The status, then the body or lines and the stream error Go records; `taps` follows the request.
fn check_recorded_response(name: &str, case: &serde_json::Value, taps: &[Tap]) {
    let status = case["upstream_status"].as_u64().unwrap() as u16;
    assert!(
        matches!(&taps[0], Tap::Metadata(s, _) if *s == status),
        "{name}: {:?}",
        taps[0]
    );
    let upstream = case["upstream_body"].as_str().unwrap();
    let rest = &taps[1..];
    let chunks: Vec<&str> = rest
        .iter()
        .filter_map(|t| match t {
            Tap::Chunk(c) if !c.trim().is_empty() => Some(c.as_str()),
            _ => None,
        })
        .collect();
    let errors: Vec<&str> = rest
        .iter()
        .filter_map(|t| match t {
            Tap::Error(e) => Some(e.as_str()),
            _ => None,
        })
        .collect();
    if !(200..300).contains(&status) || case["stream"] == false {
        // The error body, or Execute's and compact's whole body, recorded once.
        assert_eq!(chunks, [upstream], "{name}: whole body");
        assert!(
            errors.is_empty(),
            "{name}: Execute records no parse failure: {errors:?}"
        );
        return;
    }
    // Streams record every scanned line, with its newline, up to where Go stops reading.
    let lines: Vec<String> = upstream
        .split('\n')
        .filter(|l| !l.trim().is_empty())
        .map(|l| format!("{l}\n"))
        .collect();
    assert!(!chunks.is_empty(), "{name}: stream lines");
    assert_eq!(chunks, lines[..chunks.len()], "{name}: stream lines");
    match case["output"].get("stream_error") {
        Some(go) => assert_eq!(errors, [go["message"].as_str().unwrap()], "{name}: stream error"),
        None if case["output"].get("error").is_some() => {
            assert_eq!(errors.len(), 1, "{name}: the bootstrap failure: {errors:?}")
        }
        None => {
            assert_eq!(chunks.len(), lines.len(), "{name}: every line");
            assert!(errors.is_empty(), "{name}: {errors:?}");
        }
    }
}

/// Upstream capture at Go's Codex HTTP sites (`codex_executor_execute.go:93,264`,
/// `codex_executor_stream.go:101`). Go records the request header map and body as sent,
/// the response status, the error body or, on success, the whole body (Execute, compact)
/// or each scanned line (streams), and every stream failure it reports. So for each case
/// of Go's executor fixture: the recorded request is what the upstream received (less
/// the transport's own headers), the chunks are the upstream body, and the recorded
/// stream error is Go's.
#[tokio::test]
async fn capture_records_each_attempt_as_go_does() {
    let executor = executor();
    for case in GO["executor"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let mock = Mock::start().await;
        let path = if case["alt"] == "responses/compact" {
            "/responses/compact"
        } else {
            "/responses"
        };
        script_case(&mock, case, path);
        let credential = credential(case, &mock.url);
        let cfg = Config::parse(case["config"].as_str().filter(|s| !s.trim().is_empty()).unwrap_or("{}")).unwrap();
        let tap = Arc::new(Wiretap::default());
        let mut req = request(case);
        req.usage = crate::exec::UsageSink::default().with_capture(crate::exec::CaptureSink::new(tap.clone()));
        let ws_session = case["exec_metadata"]["execution_session_id"].as_str();
        let result = if ws_session.is_some() {
            let settings = Settings::from(&cfg);
            executor
                .stream_with_session(&View::new(&credential), &settings, req, ws_session)
                .await
        } else {
            executor.execute(&credential, req, &cfg).await
        };
        if let Ok(ExecResponse {
            body: ResponseBody::Stream(mut stream),
            ..
        }) = result
        {
            while stream.next().await.is_some() {}
        }
        let taps = tap.taps();
        let sent = &mock.take()[0];
        check_sent_request(name, &taps[0], sent, &format!("{}{path}", mock.url), &credential);
        check_recorded_response(name, case, &taps[1..]);
    }
}

/// Go's transport failure path: the request, then `RecordAPIResponseError`.
#[tokio::test]
async fn capture_records_a_transport_failure() {
    let tap = Arc::new(Wiretap::default());
    let mut req = plain_request(true, None);
    req.usage = crate::exec::UsageSink::default().with_capture(crate::exec::CaptureSink::new(tap.clone()));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let error = executor()
        .execute(&oauth_credential(&url), req, &Config::default())
        .await
        .err()
        .expect("nothing listens");
    let taps = tap.taps();
    assert!(matches!(&taps[0], Tap::Request { .. }), "{taps:?}");
    assert_eq!(
        taps[1..],
        [Tap::Error(String::from_utf8_lossy(&error.body).into_owned())]
    );
}

/// A loopback upstream answering every request with `status`, `content_type` and these
/// body pieces, the last one an error when `reset` (the connection breaks mid-body).
async fn broken_upstream(status: u16, content_type: &'static str, pieces: Vec<&'static str>, reset: bool) -> String {
    use axum::response::IntoResponse;
    let app = axum::Router::new().fallback(move || {
        let pieces = pieces.clone();
        async move {
            let items: Vec<Result<Bytes, std::io::Error>> = pieces
                .into_iter()
                .map(|p| Ok(Bytes::from_static(p.as_bytes())))
                .collect();
            // The reset comes after the bytes were flushed, as a peer dying mid-body.
            let reset = futures_util::stream::iter(reset.then_some(())).then(|()| async {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                Err::<Bytes, _>(std::io::Error::other("mock reset mid-body"))
            });
            (
                axum::http::StatusCode::from_u16(status).unwrap(),
                [("content-type", content_type)],
                axum::body::Body::from_stream(futures_util::stream::iter(items).chain(reset)),
            )
                .into_response()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    url
}

fn tapped_request(stream: bool, alt: Option<&str>) -> (ExecRequest, Arc<Wiretap>) {
    let tap = Arc::new(Wiretap::default());
    let mut req = plain_request(stream, alt);
    req.usage = crate::exec::UsageSink::default().with_capture(crate::exec::CaptureSink::new(tap.clone()));
    (req, tap)
}

/// Go's stream loop records each line as it scans it and returns at the terminal event,
/// so a line after `response.completed` in the same SSE event is never recorded.
#[tokio::test]
async fn capture_stops_at_the_terminal_line() {
    const COMPLETED: &str = r#"data: {"type":"response.completed","response":{"id":"r","output":[]}}"#;
    let url = broken_upstream(
        200,
        "text/event-stream",
        vec![
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"r\"}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"output\":[]}}\nid: after-terminal\n\n",
        ],
        false,
    )
    .await;
    let (req, tap) = tapped_request(true, None);
    let response = executor()
        .execute(&oauth_credential(&url), req, &Config::default())
        .await
        .unwrap();
    let ResponseBody::Stream(mut stream) = response.body else {
        panic!("a stream");
    };
    while stream.next().await.is_some() {}
    let chunks: Vec<String> = tap
        .taps()
        .into_iter()
        .filter_map(|t| match t {
            Tap::Chunk(c) if !c.is_empty() => Some(c),
            _ => None,
        })
        .collect();
    assert_eq!(chunks.last(), Some(&format!("{COMPLETED}\n")), "{chunks:?}");
    assert!(!chunks.iter().any(|c| c.contains("after-terminal")), "{chunks:?}");
}

/// Body read failures follow each Go call site: Execute (`data, errRead := io.ReadAll`)
/// records every byte that arrived, the unfinished tail included, then the error; the stream
/// path's error response records only the read error and returns it.
#[tokio::test]
async fn capture_keeps_each_sites_read_error_policy() {
    // Execute: the whole partial body, then the error.
    let url = broken_upstream(
        200,
        "text/event-stream",
        vec!["data: {\"type\":\"response.created\",\"response\":{\"id\":\"r\"}}\n\ndata: {\"type\":\"resp"],
        true,
    )
    .await;
    let (req, tap) = tapped_request(false, None);
    let result = executor()
        .execute(&oauth_credential(&url), req, &Config::default())
        .await;
    let taps = tap.taps();
    assert!(taps.len() > 2, "{taps:?} {:?}", result.err());
    assert_eq!(
        taps[2],
        Tap::Chunk(
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"r\"}}\n\ndata: {\"type\":\"resp".into()
        ),
        "{taps:?}"
    );
    assert!(matches!(&taps[3], Tap::Error(_)), "{taps:?}");
    assert_eq!(taps.len(), 4, "{taps:?}");

    // Stream: an error body that breaks is the read error, not a status error.
    let url = broken_upstream(401, "application/json", vec!["{\"error\":"], true).await;
    let (req, tap) = tapped_request(true, None);
    let error = executor()
        .execute(&oauth_credential(&url), req, &Config::default())
        .await
        .err()
        .expect("read error");
    assert_ne!(error.status, 401, "{error}");
    let taps = tap.taps();
    assert_eq!(
        taps[2..],
        [Tap::Error(String::from_utf8_lossy(&error.body).into_owned())],
        "{taps:?}"
    );
}
