//! The executor against recorded requests.

use super::*;
use crate::kimi_fixture::Downstream;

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

fn bind_session(req: &mut ExecRequest) {
    let id = crate::session::extract_session_id(&req.headers, &req.original_body, &crate::session::Meta::default());
    req.session = (!id.is_empty()).then(|| crate::session::bound_session_identity(&id));
}

/// Replaces the random parts Go and Rust both generate: interaction IDs, `created`
/// timestamps and RFC 3339 times.
fn mask_output(text: &str) -> String {
    let re =
        regex::Regex::new(r#"interaction_[0-9a-f-]{12}|"created(_at)?":\d+|\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?Z"#)
            .unwrap();
    re.replace_all(text, "<masked>").into_owned()
}

/// [`mask_output`] over one side's frames, with the per-response UUIDs of fallback item
/// IDs (Go b0db5448) numbered in order of appearance, so every item of a response must
/// share one UUID and distinct UUIDs stay distinct.
fn mask_frames<'a>(frames: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let re = regex::Regex::new("item_([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})_").unwrap();
    let mut ids: Vec<String> = Vec::new();
    frames
        .into_iter()
        .map(|frame| {
            re.replace_all(&mask_output(frame), |c: &regex::Captures<'_>| {
                let n = ids.iter().position(|id| *id == c[1]).unwrap_or_else(|| {
                    ids.push(c[1].to_owned());
                    ids.len() - 1
                });
                format!("item_<uuid{n}>_")
            })
            .into_owned()
        })
        .collect()
}

const EXECUTOR_FIXTURES: [&str; 42] = [
    "chat-nonstream",
    "chat-stream",
    "responses-nonstream",
    "responses-stream",
    "claude-nonstream",
    "claude-stream",
    "interactions-nonstream",
    "interactions-stream-gzip",
    "gemini-stream",
    "gemini-nonstream-dimension-usage",
    "chat-stream-trailer-before-content",
    "chat-stream-trailer-after-content",
    "responses-stream-trailer-after-content",
    "chat-nonstream-trailer-credit",
    "chat-nonstream-trailer-internal-invalid",
    "chat-http-429-retry-after",
    "chat-stream-http-500",
    "chat-stream-premature-eof",
    "chat-nonstream-premature-eof",
    "chat-stream-bad-frame-flag",
    "chat-stream-max-tokens",
    "chat-nonstream-content-filter",
    "chat-sensitive-words",
    "responses-apply-patch-legacy",
    "responses-apply-patch-trailer",
    "chat-custom-headers-attrs",
    "interactions-stream-ordering",
    "responses-stream-ordering",
    "interactions-nonstream-ordering",
    "count-tokens",
    "missing-credentials",
    "chat-payload-rules",
    "interactions-payload-bad-signature",
    "interactions-temperature-infinite",
    "chat-payload-nan",
    "user-turn-image-uri",
    "user-turn-document-file-uri-stream",
    "user-turn-inline-audio",
    "user-turn-whitespace-video",
    "user-turn-emptied-before-text",
    "user-turn-gemini-file-data",
    "user-turn-claude-whitespace-image-stream",
];

/// Runs one executor fixture once (turn indexes are process-wide per session, so every
/// fixture has its own session and runs exactly once): the upstream requests and the
/// downstream result must match Go's.
async fn check_executor_fixture(name: &str) {
    let fx = fixture("devin", name);
    let mock = Mock::start(&fx["responses"]).await;
    let mut cred = crate::kimi_fixture::credential("devin", &fx, None);
    cred.id = "devin-fixture.json".into();
    if cred.attributes.contains_key("base_url") {
        cred.attributes.insert("base_url".into(), mock.url.clone());
    } else if cred.metadata.contains_key("base_url") {
        cred.metadata.insert("base_url".into(), mock.url.clone().into());
    }
    let cfg = Config::parse(fx["request"]["config"].as_str().unwrap_or_default()).unwrap();
    let (down, retry_after, usage, capture) = run_fixture(&fx, &cred, &cfg).await;
    crate::kimi_fixture::assert_usage_like_go(name, &fx, &usage, down.failure.as_ref());
    // devin_executor.go's two RecordAPIRequest sites (with Go's request and response log
    // bodies) rendered as Go's request log.
    crate::kimi_fixture::assert_capture_like_go(name, &fx, &capture, &mock.url, &["Sentry-Trace"]);
    assert_event_chunks(name, &fx, &capture);
    assert_upstream_like_go(name, &fx, &mock);
    assert_downstream_like_go(name, &fx, &down, retry_after);
}

/// The fixture's request, `repeat` times: the last run's result and reports.
async fn run_fixture(
    fx: &Value,
    cred: &Credential,
    cfg: &Config,
) -> (
    Downstream,
    Option<Duration>,
    Arc<crate::kimi_fixture::UsageLog>,
    Arc<crate::kimi_fixture::CaptureLog>,
) {
    let exec = DevinExecutor::with_client(default_client());
    let runs = fx["request"]["repeat"].as_u64().unwrap_or(1);
    let (mut down, mut retry_after) = (None, None);
    let mut usage = Arc::new(crate::kimi_fixture::UsageLog::default());
    let mut capture = Arc::new(crate::kimi_fixture::CaptureLog::default());
    for _ in 0..runs {
        usage = Arc::new(crate::kimi_fixture::UsageLog::default());
        capture = Arc::new(crate::kimi_fixture::CaptureLog::default());
        let mut req = request(fx, "");
        req.usage = usage.sink().with_capture(capture.sink());
        bind_session(&mut req);
        let result = exec.execute(cred, req, cfg).await;
        retry_after = result.as_ref().err().and_then(|e| e.retry_after);
        down = Some(downstream(result).await);
    }
    (down.unwrap(), retry_after, usage, capture)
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
    let custom_trace = fx["attributes"]["header:Sentry-Trace"].is_string();
    let trace = regex::Regex::new("^[0-9a-f]{32}-[0-9a-f]{16}-1$").unwrap();
    for (r, g) in rust.iter().zip(&go) {
        assert_eq!(r.method, g.method, "{name}");
        assert_eq!(r.target, g.target, "{name}");
        let names = |c: &Captured| c.headers.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>();
        assert_eq!(names(r), names(g), "{name}: header order");
        for ((n, rv), (_, gv)) in r.headers.iter().zip(&g.headers) {
            match n.as_str() {
                "Host" => {}
                "Sentry-Trace" if !custom_trace => {
                    assert!(trace.is_match(rv), "{name}: sentry trace {rv}");
                }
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

fn assert_downstream_like_go(name: &str, fx: &Value, down: &Downstream, retry_after: Option<Duration>) {
    let go = &fx["downstream"];
    if let Some(status) = go["err_status"].as_i64()
        && go["stream_err"].is_null()
    {
        let status = if status == -1 { 500 } else { status as u16 };
        assert_eq!(down.err_status, Some(status), "{name}: error status");
        assert_eq!(down.err_body.as_deref(), go["err_body"].as_str(), "{name}: error body");
        let want = fx["extra"]["retry_after_secs"].as_f64().map(Duration::from_secs_f64);
        assert_eq!(retry_after, want, "{name}: retry hint");
        return;
    }
    if let Some(body) = go["body"].as_str().filter(|b| !b.is_empty()) {
        assert_eq!(
            down.body.as_deref().map(|b| mask_frames([b])),
            Some(mask_frames([body])),
            "{name}: body"
        );
        return;
    }
    let source = fx["request"]["source"].as_str().unwrap();
    let client = crate::kimi_fixture::format(source);
    let go_frames: Vec<String> = if source == "openai-response" {
        go["frames"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c.as_str().unwrap().to_owned())
            .collect()
    } else {
        go["chunks"]
            .as_array()
            .map(|c| {
                c.iter()
                    .filter_map(|c| crate::xlate::stream::frame(client, c.as_str().unwrap().as_bytes()))
                    .map(|f| String::from_utf8(f).unwrap())
                    .collect()
            })
            .unwrap_or_default()
    };
    let go_frames = mask_frames(go_frames.iter().map(String::as_str));
    let rust_frames = mask_frames(down.chunks.iter().map(String::as_str));
    assert_eq!(rust_frames, go_frames, "{name}: stream frames");
    match go["stream_err"].as_str() {
        Some(message) => {
            let status = go["err_status"].as_i64().unwrap();
            let status = if status == -1 { 500 } else { status as u16 };
            assert_eq!(down.err_status, Some(status), "{name}: stream error status");
            assert_eq!(down.err_body.as_deref(), Some(message), "{name}: stream error");
        }
        None => assert!(down.err_status.is_none(), "{name}: unexpected stream error"),
    }
}

#[tokio::test]
async fn executor_matches_go_fixtures() {
    for name in EXECUTOR_FIXTURES {
        check_executor_fixture(name).await;
    }
}

#[tokio::test]
async fn turn_index_advances_per_session_like_go() {
    // Two requests on one session: the second carries turn index 1 (field 15.2).
    check_executor_fixture("turn-index-repeat").await;
}
