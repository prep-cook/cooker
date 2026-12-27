//! `execute_interactions` against the recorded Interactions requests. The other clients'
//! recordings run through the execution contract in `ck-translate`.

use super::*;
use crate::exec::Operation;

/// Overwrites the bytes of nested protobuf string fields (`path` of field numbers) with
/// `X`, so random values of equal length compare equal.
pub(super) fn mask_proto(msg: &mut [u8], path: &[i64]) {
    let mut pos = 0;
    while pos < msg.len() {
        let Ok((num, wire, n)) = pb::consume_tag(&msg[pos..]) else {
            return;
        };
        pos += n;
        if wire != pb::BYTES {
            let Ok(n) = pb::consume_field_value(num, wire, &msg[pos..]) else {
                return;
            };
            pos += n;
            continue;
        }
        let Ok((len, n)) = pb::consume_varint(&msg[pos..]) else {
            return;
        };
        let start = pos + n;
        let end = start + len as usize;
        if num == path[0] {
            if path.len() == 1 {
                msg[start..end].fill(b'X');
            } else {
                mask_proto(&mut msg[start..end], &path[1..]);
            }
        }
        pos = end;
    }
}

/// Go fills `runtime.GOOS` into client metadata; the fixtures were recorded on Linux.
pub(super) fn go_os_matches_fixture() -> bool {
    crate::kimi_http::go_os() == "linux"
}

/// Replaces the random parts Go and Rust both generate: interaction IDs, `created`
/// timestamps and RFC 3339 times.
fn mask_output(text: &str) -> String {
    let re =
        regex::Regex::new(r#"interaction_[0-9a-f-]{12}|"created(_at)?":\d+|\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?Z"#)
            .unwrap();
    re.replace_all(text, "<masked>").into_owned()
}

/// The served model the executor reports.
#[derive(Default)]
struct ServedModel(Mutex<String>);

impl crate::exec::UsageObserver for ServedModel {
    fn request(&self, _: Format, _: &[u8]) {}
    fn response_model(&self, model: &str) {
        *self.0.lock().unwrap() = model.trim().to_owned();
    }
}

fn interactions_request(fx: &Value) -> ExecRequest {
    let r = &fx["request"];
    let body = Bytes::from(r["body"].as_str().unwrap().to_owned());
    let id = crate::session::extract_session_id(&http::HeaderMap::new(), &body, &crate::session::Meta::default());
    ExecRequest {
        operation: Operation::Generate,
        source_format: Format::Interactions,
        response_format: Format::Interactions,
        requested_model: r["model"].as_str().unwrap().into(),
        model: r["model"].as_str().unwrap().into(),
        original_body: body.clone(),
        body,
        stream: r["stream"].as_bool().unwrap(),
        alt: None,
        session: (!id.is_empty()).then(|| crate::session::bound_session_identity(&id)),
        execution_session: None,
        derived_session: None,
        request_path: String::new(),
        headers: http::HeaderMap::new(),
        resolved_model: None,
        usage: Default::default(),
    }
}

/// Runs one fixture (turn indexes are process-wide per session, so every fixture has its
/// own session and runs exactly once): the upstream requests, the request log and the
/// result must match Go's.
async fn check(name: &str) {
    let fx = fixture("devin", name);
    // These upstream frames carry counts but no total. The recording adds one.
    let go_only = matches!(
        name,
        "interactions-nonstream" | "interactions-stream-gzip" | "interactions-nonstream-ordering" | "turn-index-repeat"
    )
    .then(|| regex::Regex::new(r#",\s*"total_tokens": ?\d+"#).unwrap());
    // The recording omits the marker on the buffered legacy tool call.
    let rust_only = (name == "interactions-nonstream-ordering")
        .then(|| regex::Regex::new(r#",\s*"invalid_json_str": ?true"#).unwrap());
    let mock = Mock::start(&fx["responses"]).await;
    let mut cred = crate::kimi_fixture::credential("devin", &fx, Some(("base_url", mock.url.clone())));
    cred.id = "devin-fixture.json".into();
    let cfg = Config::parse(fx["request"]["config"].as_str().unwrap_or_default()).unwrap();
    let exec = DevinExecutor::with_client(default_client());
    let (mut capture, mut served, mut result) = Default::default();
    for _ in 0..fx["request"]["repeat"].as_u64().unwrap_or(1) {
        capture = Arc::new(crate::kimi_fixture::CaptureLog::default());
        served = Arc::new(ServedModel::default());
        let mut req = interactions_request(&fx);
        req.usage = crate::exec::UsageSink::new(served.clone()).with_capture(capture.sink());
        result = Some(collected(exec.execute_interactions(&cred, req, &cfg).await).await);
    }
    // The request log: Go's text around the JSON view of the frame sent and the frames read.
    crate::kimi_fixture::assert_capture_like_go(
        name,
        &fx,
        &capture,
        &mock.url,
        &["Sentry-Trace"],
        go_only.as_ref(),
        rust_only.as_ref(),
    );
    assert_event_chunks(name, &fx, &capture);
    assert_upstream_like_go(name, &fx, &mock);
    let go = &fx["downstream"];
    match result.unwrap() {
        Ok(out) => {
            let want: Vec<String> = match go["chunks"].as_array() {
                Some(chunks) => chunks.iter().map(|c| c.as_str().unwrap().to_owned()).collect(),
                None => vec![go["body"].as_str().unwrap().to_owned()],
            };
            assert_eq!(
                payloads(&out, rust_only.as_ref()),
                payloads(&want, go_only.as_ref()),
                "{name}: result"
            );
            assert_eq!(
                fx["extra"]["usage"][0]["response_model"],
                served.0.lock().unwrap().as_str(),
                "{name}: served model"
            );
        }
        Err(e) => {
            // -1 is Go's plain error, which the server answers with 500.
            let status = go["err_status"].as_i64().unwrap_or_else(|| panic!("{name}: {e:?}"));
            assert_eq!(i64::from(e.status), if status == -1 { 500 } else { status }, "{name}");
            assert_eq!(
                String::from_utf8_lossy(&e.body),
                go["err_body"].as_str().unwrap(),
                "{name}"
            );
        }
    }
}

/// Each JSON event of `frames`, or the one buffered body, its random parts masked.
fn payloads(frames: &[String], extra_field: Option<&regex::Regex>) -> Vec<String> {
    let lines = frames.iter().flat_map(|f| f.lines());
    lines
        .filter(|l| !l.is_empty() && !l.starts_with("event:"))
        .map(|l| {
            let text = mask_output(l.strip_prefix("data:").unwrap_or(l).trim());
            match extra_field {
                Some(field) => field.replace_all(&text, "").into_owned(),
                None => text,
            }
        })
        .collect()
}

async fn collected(result: Result<ExecResponse, ExecError>) -> Result<Vec<String>, ExecError> {
    let text = |b: Bytes| String::from_utf8(b.to_vec()).unwrap();
    match result?.body {
        ResponseBody::Buffered(body) => Ok(vec![text(body)]),
        ResponseBody::Stream(stream) => {
            let items: Vec<_> = stream.collect().await;
            items.into_iter().map(|i| i.map(text)).collect()
        }
    }
}

fn assert_event_chunks(name: &str, fx: &Value, capture: &crate::kimi_fixture::CaptureLog) {
    // The stream's raw chunks: Go passes the header line, then each interactions event
    // with one trailing newline (the formatted log trims both).
    let chunks = capture.chunks();
    if let Some(at) = chunks
        .iter()
        .position(|c| c == b"=== INTERMEDIATE INTERACTIONS STREAM ===\n")
    {
        for event in chunks[at + 1..].iter().filter(|c| c.starts_with(b"{")) {
            assert!(
                event.ends_with(b"}\n"),
                "{name}: event chunk {:?}",
                String::from_utf8_lossy(event)
            );
        }
    } else {
        assert!(
            !fx["request"]["stream"].as_bool().unwrap_or(false) || chunks.len() <= 1,
            "{name}: stream chunks {chunks:?}"
        );
    }
}

fn assert_upstream_like_go(name: &str, fx: &Value, mock: &Mock) {
    let go: Vec<Captured> = fx["upstream"]
        .as_array()
        .map(|u| u.iter().map(Captured::from_fixture).collect())
        .unwrap_or_default();
    let rust = mock.captured();
    assert_eq!(rust.len(), go.len(), "{name}: upstream request count");
    let trace = regex::Regex::new("^[0-9a-f]{32}-[0-9a-f]{16}-1$").unwrap();
    for (r, g) in rust.iter().zip(&go) {
        assert_eq!(r.method, g.method, "{name}");
        assert_eq!(r.target, g.target, "{name}");
        let names = |c: &Captured| c.headers.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>();
        assert_eq!(names(r), names(g), "{name}: header order");
        for ((n, rv), (_, gv)) in r.headers.iter().zip(&g.headers) {
            match n.as_str() {
                "Host" => {}
                "Sentry-Trace" => assert!(trace.is_match(rv), "{name}: sentry trace {rv}"),
                // The frame embeds runtime.GOOS, so its length matches Go's only on Linux.
                "Content-Length" => {
                    assert_eq!(rv, &r.body.len().to_string(), "{name}: header {n}");
                    if go_os_matches_fixture() {
                        assert_eq!(rv, gv, "{name}: header {n}");
                    }
                }
                _ => assert_eq!(rv, gv, "{name}: header {n}"),
            }
        }
        let (mut rb, mut gb) = (r.body.clone(), g.body.clone());
        if go_os_matches_fixture() {
            for body in [&mut rb, &mut gb] {
                assert_eq!(&body[..1], &[0], "{name}: data frame");
                mask_proto(&mut body[5..], &[3, 1]);
            }
            assert_eq!(b64(&rb), b64(&gb), "{name}: GetChatMessage frame");
        }
    }
}

#[tokio::test]
async fn interactions_requests_match_go_fixtures() {
    for name in [
        "interactions-nonstream",
        "interactions-stream-gzip",
        "interactions-nonstream-ordering",
        "interactions-payload-bad-signature",
        "interactions-temperature-infinite",
        "user-turn-image-uri",
        "user-turn-document-file-uri-stream",
        "user-turn-inline-audio",
        "user-turn-whitespace-video",
        "user-turn-emptied-before-text",
        // Two requests on one session: the second carries turn index 1 (field 15.2).
        "turn-index-repeat",
    ] {
        check(name).await;
    }
}
