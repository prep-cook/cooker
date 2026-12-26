use super::*;

fn pairs(name: &str) -> Vec<(&'static str, &'static str)> {
    fixture()["vectors"][name]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| (p["in"].as_str().unwrap(), p["out"].as_str().unwrap()))
        .collect()
}

/// `helps.FilterSSEUsageMetadata`, in Go's call order (trace IDs are remembered).
#[test]
fn filter_sse_usage_matches_go() {
    let vectors = pairs("filter_sse_usage");
    assert!(vectors.len() > 20);
    for (input, want) in vectors {
        let got = sse::filter_sse_usage_metadata(input.as_bytes());
        assert_eq!(String::from_utf8_lossy(&got), want, "input {input:?}");
    }
}

#[test]
fn json_payload_matches_go() {
    for (input, want) in pairs("json_payload") {
        let got = sse::json_payload(input.as_bytes()).unwrap_or_default();
        assert_eq!(String::from_utf8_lossy(got), want, "input {input:?}");
    }
}

#[test]
fn boundary_user_turns_match_go() {
    let leading = pairs("leading_user_content");
    for (i, (input, want)) in leading.iter().enumerate() {
        let path = if i == leading.len() - 1 {
            "request.contents"
        } else {
            "contents"
        };
        let got = payload::ensure_leading_user_content(input.as_bytes().to_vec(), path);
        assert_eq!(String::from_utf8_lossy(&got), *want, "leading {input:?}");
    }
    for (input, want) in pairs("trailing_user") {
        let got = payload::ensure_trailing_user_content(input.as_bytes().to_vec(), "contents");
        assert_eq!(String::from_utf8_lossy(&got), want, "trailing {input:?}");
    }
}

/// `TranslateStreamWithClaudeInputTokens` with a transform-less upstream: chunks pass
/// through; the first `message_start` keeps the upstream's count, else 0 (owner decision E1:
/// no local estimate, so Go's estimated `out` is not expected).
#[test]
fn claude_input_tokens_keep_the_upstream_count() {
    let cases = fixture()["vectors"]["claude_input_tokens"].as_array().unwrap();
    assert!(cases.len() >= 7);
    for case in cases {
        let original = case["original"].as_str().unwrap();
        let mut state = ClaudeInputTokens::new(
            Format::Claude,
            Format::Gemini,
            Format::Claude,
            Bytes::from(original.to_owned()),
        );
        let mut got = Vec::new();
        for chunk in case["chunks"].as_array().unwrap() {
            let mut out = vec![Bytes::from(chunk.as_str().unwrap().to_owned())];
            state.apply(&mut out);
            got.extend(out.into_iter().map(|b| String::from_utf8(b.to_vec()).unwrap()));
        }
        let want: Vec<String> = case["chunks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();
        assert_eq!(got, want, "original {original}");
    }
}

#[test]
fn white_images_are_go_pngs() {
    use base64::Engine;
    for (ratio, (w, h)) in [
        ("16:9", (1344u32, 768u32)),
        ("21:9", (1536, 672)),
        ("7:3", (1024, 1024)),
    ] {
        let mut body =
            br#"{"contents":[{"parts":[{"text":"x"}]}],"generationConfig":{"imageConfig":{"aspectRatio":""}}}"#
                .to_vec();
        crate::json::set_str(&mut body, "generationConfig.imageConfig.aspectRatio", ratio);
        let out = payload::fix_image_aspect_ratio("gemini-2.5-flash-image-preview", body);
        let data = crate::json::get(&out, "contents.0.parts.1.inlineData.data")
            .str()
            .into_owned();
        let png = base64::engine::general_purpose::STANDARD.decode(data).unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        // IHDR width and height.
        assert_eq!(u32::from_be_bytes(png[16..20].try_into().unwrap()), w, "{ratio}");
        assert_eq!(u32::from_be_bytes(png[20..24].try_into().unwrap()), h, "{ratio}");
    }
}

/// Go schedules one unconditional delete ten minutes after every remember and never
/// cancels it (rememberStopWithoutUsage), so the first timer wins and an old timer can
/// delete a re-remembered trace.
#[test]
fn stop_memory_follows_go_timers() {
    use std::time::{Duration, Instant};
    let t0 = Instant::now();
    let at0 = |secs: f64| t0 + Duration::from_secs_f64(secs);
    let filter = |line: &str, now| String::from_utf8(sse::filter_sse_usage_metadata_at(line.as_bytes(), now)).unwrap();
    let stop = |t: &str| format!(r#"data: {{"traceId":"{t}","candidates":[{{"finishReason":"STOP"}}]}}"#);
    let usage = |t: &str| format!(r#"data: {{"traceId":"{t}","usageMetadata":{{"n":1}}}}"#);
    let renamed = |t: &str| format!(r#"data: {{"traceId":"{t}","cpaUsageMetadata":{{"n":1}}}}"#);

    // A second remember does not extend the first one's lifetime.
    filter(&stop("clock-a"), at0(0.0));
    filter(&stop("clock-a"), at0(599.0));
    assert_eq!(filter(&usage("clock-a"), at0(600.5)), renamed("clock-a"));

    // Within the window the usage chunk keeps its usage and consumes the entry.
    filter(&stop("clock-b"), at0(0.0));
    assert_eq!(filter(&usage("clock-b"), at0(100.0)), usage("clock-b"));
    assert_eq!(filter(&usage("clock-b"), at0(101.0)), renamed("clock-b"));
    // Re-remembered after consumption: the first timer still deletes it at 600s.
    filter(&stop("clock-b"), at0(200.0));
    assert_eq!(filter(&usage("clock-b"), at0(601.0)), renamed("clock-b"));

    // Without an older timer the same timeline keeps the usage.
    filter(&stop("clock-c"), at0(200.0));
    assert_eq!(filter(&usage("clock-c"), at0(601.0)), usage("clock-c"));
}

/// Before a terminal error reaches a Responses client, the frame the translator is still
/// joining is written first (Go's responsesSSEFramer.Flush in WriteTerminalError).
#[tokio::test]
async fn pending_responses_frame_is_flushed_before_terminal_error() {
    struct Pending(Option<Bytes>);
    impl StreamTranslator for Pending {
        fn event(&mut self, event: &[u8]) -> Result<Vec<Bytes>, crate::xlate::Error> {
            if event == br#"{"fail":1}"# {
                return Err(crate::xlate::Error("bad tool input".into()));
            }
            self.0 = Some(Bytes::from(format!(
                "event: x\ndata: {}\n\n",
                String::from_utf8_lossy(event)
            )));
            Ok(Vec::new())
        }
        fn finish(&mut self) -> Result<Vec<Bytes>, crate::xlate::Error> {
            Ok(Vec::new())
        }
        fn flush_frames(&mut self) -> Vec<Bytes> {
            self.0.take().into_iter().collect()
        }
    }
    let output = Output {
        translator: Box::new(Pending(None)),
        client: Format::OpenAIResponse,
        raw: false,
        claude: ClaudeInputTokens::new(
            Format::OpenAIResponse,
            Format::Gemini,
            Format::OpenAIResponse,
            Bytes::new(),
        ),
        usage: Default::default(),
        capture: Default::default(),
        claude_errors: false,
        retained: None,
        drop_rule: Default::default(),
        finish_signal: None,
        replay: None,
    };
    let lines = futures_util::stream::iter([
        Ok(Bytes::from_static(br#"data: {"a":1}"#)),
        Ok(Bytes::from_static(br#"data: {"fail":1}"#)),
        Ok(Bytes::from_static(br#"data: {"never":1}"#)),
    ])
    .boxed();
    let items: Vec<Result<Bytes, ExecError>> = gemini_lines(lines, output, Format::Gemini).collect().await;
    assert_eq!(items.len(), 2, "{items:?}");
    assert_eq!(
        items[0].as_ref().unwrap(),
        &Bytes::from_static(b"event: x\ndata: {\"a\":1}\n\n")
    );
    let error = items[1].as_ref().unwrap_err();
    assert_eq!((error.status, &error.body[..]), (502, EMPTY_TRANSLATION.as_bytes()));
}

#[derive(Default)]
struct PatchHooks {
    seen: Arc<Mutex<Vec<String>>>,
    fail_on: Option<&'static [u8]>,
    failed: bool,
    finalize_fails: bool,
}

impl StreamTranslator for PatchHooks {
    fn event(&mut self, event: &[u8]) -> Result<Vec<Bytes>, crate::xlate::Error> {
        self.seen
            .lock()
            .unwrap()
            .push(String::from_utf8_lossy(event).into_owned());
        if self.fail_on == Some(event) {
            self.failed = true;
            return Ok(vec![Bytes::from_static(b"event: response.failed\ndata: {}\n\n")]);
        }
        Ok(vec![Bytes::from(format!(
            "data: {}\n\n",
            String::from_utf8_lossy(event)
        ))])
    }

    fn finish(&mut self) -> Result<Vec<Bytes>, crate::xlate::Error> {
        self.seen.lock().unwrap().push("finish".into());
        Ok(Vec::new())
    }

    fn tool_input_failed(&self) -> bool {
        self.failed
    }

    fn finalize_tool_input(&mut self) -> Vec<Bytes> {
        self.seen.lock().unwrap().push("finalize".into());
        if self.finalize_fails {
            self.failed = true;
            return vec![Bytes::from_static(b"event: response.failed\ndata: {\"eof\":1}\n\n")];
        }
        Vec::new()
    }
}

async fn run_patch_hooks(hooks: PatchHooks) -> Vec<String> {
    let output = Output {
        translator: Box::new(hooks),
        client: Format::OpenAI,
        raw: false,
        claude: ClaudeInputTokens::new(Format::OpenAI, Format::Gemini, Format::OpenAI, Bytes::new()),
        usage: Default::default(),
        capture: Default::default(),
        claude_errors: false,
        retained: None,
        drop_rule: Default::default(),
        finish_signal: None,
        replay: None,
    };
    let lines = futures_util::stream::iter([
        Ok(Bytes::from_static(br#"data: {"a":1}"#)),
        Ok(Bytes::from_static(br#"data: {"b":2}"#)),
    ])
    .boxed();
    let items: Vec<Result<Bytes, ExecError>> = gemini_lines(lines, output, Format::Gemini).collect().await;
    items
        .into_iter()
        .map(|i| match i {
            Ok(b) => String::from_utf8(b.to_vec()).unwrap(),
            Err(e) => format!("ERR {} {}", e.status, String::from_utf8_lossy(&e.body)),
        })
        .collect()
}

/// helps.StopApplyPatchStream / EndApplyPatchStream: a failed tool input ends the stream
/// with the sanitized 502 right after that event's frames, and at EOF the translator's
/// finalization runs before the synthetic `[DONE]` (which a stopped stream never sees).
#[tokio::test]
async fn apply_patch_hooks_follow_go_order() {
    let stop = format!("ERR 502 {EMPTY_TRANSLATION}");

    let seen = Arc::new(Mutex::new(Vec::new()));
    let out = run_patch_hooks(PatchHooks {
        seen: seen.clone(),
        ..PatchHooks::default()
    })
    .await;
    assert_eq!(out, ["data: {\"a\":1}\n\n", "data: {\"b\":2}\n\n", "data: [DONE]\n\n"]);
    assert_eq!(
        *seen.lock().unwrap(),
        [r#"{"a":1}"#, r#"{"b":2}"#, "finalize", "[DONE]", "finish"]
    );

    let seen = Arc::new(Mutex::new(Vec::new()));
    let out = run_patch_hooks(PatchHooks {
        seen: seen.clone(),
        fail_on: Some(br#"{"a":1}"#),
        ..PatchHooks::default()
    })
    .await;
    assert_eq!(out, ["event: response.failed\ndata: {}\n\n".to_owned(), stop.clone()]);
    assert_eq!(*seen.lock().unwrap(), [r#"{"a":1}"#]);

    let seen = Arc::new(Mutex::new(Vec::new()));
    let out = run_patch_hooks(PatchHooks {
        seen: seen.clone(),
        finalize_fails: true,
        ..PatchHooks::default()
    })
    .await;
    assert_eq!(
        out,
        [
            "data: {\"a\":1}\n\n".to_owned(),
            "data: {\"b\":2}\n\n".to_owned(),
            "event: response.failed\ndata: {\"eof\":1}\n\n".to_owned(),
            stop
        ]
    );
    assert_eq!(*seen.lock().unwrap(), [r#"{"a":1}"#, r#"{"b":2}"#, "finalize"]);
}

/// TestGeminiExecutorAppliesPayloadRulesAfterLeadingUserNormalization (868e137): the
/// rules see the synthetic leading user turn, not the client's first turn.
#[tokio::test]
async fn payload_rules_run_after_the_leading_user_turn() {
    let reply = serde_json::json!({
        "status": 200,
        "headers": [["Content-Type", "application/json"]],
        "body": r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP"}]}"#,
    });
    let mock = Mock::start(&reply).await;
    let cfg = Config::parse(
        r#"
requests:
  payload:
    override:
      - models: [{name: gemini-3.7-flash, protocol: gemini}]
        params: {"contents.0.parts.0.text": payload override}
"#,
    )
    .unwrap();
    let s = serde_json::json!({
        "provider": "gemini", "config_auth": -1, "op": "execute", "source": "gemini", "model": "gemini-3.7-flash",
        "attributes": {"api_key": "test-key", "base_url": "http://UPSTREAM"},
        "payload": r#"{"contents":[{"role":"model","parts":[{"text":"prior output"}]},{"role":"user","parts":[{"text":"continue"}]}]}"#,
    });
    let cred = credential(&s, &cfg, mock.addr());
    GeminiExecutor::default()
        .execute(&cred, request(&s), &cfg)
        .await
        .unwrap();
    let wire = mock.request().unwrap();
    let body = wire.split_once("\r\n\r\n").unwrap().1.as_bytes().to_vec();
    assert_eq!(gj::get(&body, "contents.#").int(), 3, "{wire}");
    assert_eq!(gj::get(&body, "contents.0.role").str(), "user", "{wire}");
    assert_eq!(
        gj::get(&body, "contents.0.parts.0.text").str(),
        "payload override",
        "{wire}"
    );
    assert_eq!(
        gj::get(&body, "contents.1.parts.0.text").str(),
        "prior output",
        "{wire}"
    );
}

/// A count whose original request fails to translate refuses rather than checking
/// `default` rules against an empty baseline: Go's partial translation keeps the
/// client's temperature, so no default would apply.
#[tokio::test]
async fn count_refuses_when_the_original_does_not_translate() {
    let reply = serde_json::json!({
        "status": 200,
        "headers": [["Content-Type", "application/json"]],
        "body": r#"{"totalTokens":3}"#,
    });
    let mock = Mock::start(&reply).await;
    let cfg = Config::parse(
        r#"
requests:
  payload:
    default:
      - models: [{name: gemini-3.7-flash, protocol: gemini}]
        params: {"generationConfig.temperature": 0.9}
"#,
    )
    .unwrap();
    let s = serde_json::json!({
        "provider": "gemini", "config_auth": -1, "op": "count", "source": "claude", "model": "gemini-3.7-flash",
        "attributes": {"api_key": "test-key", "base_url": "http://UPSTREAM"},
        "payload": r#"{"model":"gemini-3.7-flash","max_tokens":16,"temperature":0.2,"messages":[{"role":"user","content":[{"type":"text","text":"hi"}]}]}"#,
        "original": r#"{"model":"gemini-3.7-flash","max_tokens":16,"temperature":0.2,"messages":[{"role":"user","content":[{"type":"container_upload","source":{"type":"file","file_id":"f1"}}]}]}"#,
    });
    let cred = credential(&s, &cfg, mock.addr());
    let got = GeminiExecutor::default().execute(&cred, request(&s), &cfg).await;
    assert!(got.is_err(), "{:?}", mock.request());
    assert_eq!(mock.request(), None);
}

/// Go ignores a refusal only the original (baseline) body hits: the working body is the
/// one sent (TranslateRequestPairWithAPIKeyModelCompatibilityAndUpdateIntent).
#[tokio::test]
async fn a_refused_baseline_alone_does_not_refuse_the_request() {
    let reply = serde_json::json!({
        "status": 200,
        "headers": [["Content-Type", "application/json"]],
        "body": r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP"}]}"#,
    });
    let mock = Mock::start(&reply).await;
    let cfg = Config::parse("").unwrap();
    let mut s = serde_json::json!({
        "provider": "gemini", "config_auth": -1, "op": "execute", "source": "claude", "model": "gemini-2.5-pro",
        "attributes": {"api_key": "test-key", "base_url": "http://UPSTREAM"},
        "payload": r#"{"model":"gemini-2.5-pro","max_tokens":16,"messages":[{"role":"user","content":[{"type":"text","text":"hi"}]}]}"#,
        "original": r#"{"model":"gemini-2.5-pro","max_tokens":16,"messages":[{"role":"user","content":[{"type":"container_upload","source":{"type":"file","file_id":"f1"}}]}]}"#,
    });
    let cred = credential(&s, &cfg, mock.addr());
    GeminiExecutor::default()
        .execute(&cred, request(&s), &cfg)
        .await
        .unwrap();
    let wire = mock.request().unwrap();
    assert!(wire.contains(r#""text":"hi""#), "{wire}");
    // The working body's own refusal still answers without calling upstream.
    s["payload"] = s["original"].clone();
    let mock = Mock::start(&reply).await;
    let cred = credential(&s, &cfg, mock.addr());
    assert!(
        GeminiExecutor::default()
            .execute(&cred, request(&s), &cfg)
            .await
            .is_err()
    );
    assert_eq!(mock.request(), None);
}

/// Gemini and Vertex keep the delay an answer states, however long.
#[tokio::test]
async fn a_rate_limit_delay_longer_than_a_week_is_kept() {
    use futures_util::StreamExt as _;
    let mut headers = http::HeaderMap::new();
    headers.insert(http::header::RETRY_AFTER, "691200".parse().unwrap());
    let error = crate::gemini_exec::refused(crate::proxy::Upstream {
        status: 429,
        headers,
        body: futures_util::stream::empty().boxed(),
    })
    .await;
    assert_eq!(error.retry_after, Some(std::time::Duration::from_secs(691_200)));
}
