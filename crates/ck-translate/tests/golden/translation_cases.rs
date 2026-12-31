use super::*;
use ck_provider::xlate::stream_translator;

const RESPONSES: Format = Format::OpenAIResponse;
const ANTIGRAVITY: Format = Format::Antigravity;

/// `depth` arrays, one inside the other.
fn nested(depth: usize) -> Vec<u8> {
    [vec![b'['; depth], vec![b']'; depth]].concat()
}

fn has_deep_run(out: &[u8], depth: usize) -> bool {
    out.windows(depth).any(|w| w.iter().all(|&c| c == b'['))
}

#[test]
fn fragmented_sse_keeps_tool_state_request_local() {
    let ctx = ResponseCtx {
        model: "m",
        original_request: b"{}",
        translated_request: b"{}",
    };
    let input = b"event: message\ndata: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"f\",\"args\":{\"x\":1}}}]}}]}}\r\n\r\ndata: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"g\",\"args\":{\"y\":2}}}]}}]}}\n\n";
    for width in [1, 7, 23, input.len()] {
        let mut framer = Framer::default();
        let mut stream = stream_translator(Format::OpenAI, ANTIGRAVITY, &ctx).unwrap();
        let mut output = Vec::new();
        for chunk in input.chunks(width) {
            for event in framer.push(chunk).unwrap() {
                // The executor passes the payload of each frame.
                let payload = event
                    .split(|&c| c == b'\n')
                    .find_map(|line| line.strip_prefix(b"data: "))
                    .unwrap();
                output.extend(stream.event(payload.trim_ascii()).unwrap());
            }
        }
        assert_eq!(output.len(), 2);
        for (index, arguments) in [(0, "{\"x\":1}"), (1, "{\"y\":2}")] {
            let raw = std::str::from_utf8(&output[index]).unwrap();
            assert!(
                raw.starts_with("data: ") && raw.ends_with("\n\n"),
                "OpenAI clients get data frames"
            );
            let value: Value = serde_json::from_str(raw.trim().strip_prefix("data: ").unwrap()).unwrap();
            let call = &value["choices"][0]["delta"]["tool_calls"][0];
            assert_eq!(call["index"], index, "each stream counts its own calls");
            assert_eq!(call["function"]["arguments"], arguments);
        }
    }
}

#[test]
fn deeply_nested_client_bodies_translate_without_overflowing() {
    let depth = 50_000;
    let body = [
        &br#"{"messages":[{"role":"user","content":"x"},{"role":"assistant","tool_calls":[{"id":"c","type":"function","function":{"name":"t","arguments":"{\"x\":"#[..],
        &nested(depth),
        b"}\"}}]},{\"role\":\"tool\",\"tool_call_id\":\"c\",\"content\":\"r\"}]}",
    ]
    .concat();
    let ctx = RequestCtx { model: "gemini-test" };
    let out = translate_request(Format::OpenAI, ANTIGRAVITY, &ctx, &body).unwrap();
    assert!(has_deep_run(&out, depth));
}

#[test]
fn deeply_nested_upstream_bodies_translate_without_overflowing() {
    let depth = 50_000;
    let rctx = ResponseCtx {
        model: "m",
        original_request: b"{}",
        translated_request: b"{}",
    };
    // Non-stream: a body whose function-call arguments nest deeply.
    let body = [
        &br#"{"response":{"candidates":[{"content":{"parts":[{"functionCall":{"name":"f","args":{"x":"#[..],
        &nested(depth),
        b"}}}]}}]}}",
    ]
    .concat();
    let out = (pair(Format::Claude, ANTIGRAVITY).unwrap().non_stream)(&rctx, &body).unwrap();
    assert!(has_deep_run(&out, depth));
    // Stream: the same payload as one upstream event.
    let mut stream = stream_translator(Format::OpenAI, ANTIGRAVITY, &rctx).unwrap();
    let chunks = stream.event(&body).unwrap();
    assert_eq!(chunks.len(), 1);
}

#[test]
fn deeply_nested_retained_state_translates_without_overflowing() {
    let depth = 50_000;
    // Responses completions echo the request's metadata (Go's Value() re-marshal) while
    // the upstream events themselves are shallow.
    let original = [
        &br#"{"model":"m","input":"q","metadata":{"x":"#[..],
        &nested(depth),
        b"}}",
    ]
    .concat();
    let ctx = ResponseCtx {
        model: "gemini-2.5-pro",
        original_request: &original,
        translated_request: b"{}",
    };
    let mut stream = stream_translator(RESPONSES, ANTIGRAVITY, &ctx).unwrap();
    let mut out = vec![];
    for event in [
        &br#"{"response":{"responseId":"r","candidates":[{"content":{"parts":[{"text":"x"}]}}]}}"#[..],
        b"[DONE]",
    ] {
        out.extend(stream.event(event).unwrap());
    }
    out.extend(stream.finish().unwrap());
    let completed = out
        .iter()
        .find(|f| f.starts_with(b"event: response.completed"))
        .unwrap();
    assert!(has_deep_run(completed, depth));
    let body =
        br#"{"response":{"responseId":"r","candidates":[{"content":{"parts":[{"text":"x"}]},"finishReason":"STOP"}]}}"#;
    let buffered = (pair(RESPONSES, ANTIGRAVITY).unwrap().non_stream)(&ctx, body).unwrap();
    assert!(has_deep_run(&buffered, depth));
}

#[test]
fn apply_patch_failures_reach_the_stream_contract() {
    let original = br#"{"model":"m","input":"q","tools":[{"type":"custom","name":"apply_patch"}]}"#;
    let ctx = ResponseCtx {
        model: "gemini-2.5-pro",
        original_request: original,
        translated_request: b"{}",
    };
    let new = |ctx: &ResponseCtx<'_>| stream_translator(RESPONSES, ANTIGRAVITY, ctx).unwrap();
    let failed = |frame: &bytes::Bytes| frame.starts_with(b"event: response.failed\ndata: ");
    let text = br#"{"response":{"candidates":[{"content":{"parts":[{"text":"x"}]}}]}}"#;

    // Invalid patch input: the event's frames end in response.failed, then the executor
    // stops with the 502 message.
    let mut stream = new(&ctx);
    let frames = stream
        .event(br#"{"response":{"responseId":"r","candidates":[{"content":{"parts":[{"text":"hi"},{"functionCall":{"name":"apply_patch","args":{"input":5}}}]}}]}}"#)
        .unwrap();
    assert!(stream.tool_input_failed());
    assert!(failed(frames.last().unwrap()), "{frames:?}");
    assert!(frames.iter().filter(|f| failed(f)).count() == 1);

    // A patch-enabled stream that ends without its terminator fails at EOF.
    let mut stream = new(&ctx);
    stream.event(text).unwrap();
    assert!(!stream.tool_input_failed());
    let frames = stream.finalize_tool_input();
    assert_eq!(frames.len(), 1);
    assert!(failed(&frames[0]));
    assert!(stream.tool_input_failed());
    assert!(stream.finalize_tool_input().is_empty(), "the failure is reported once");

    // A completed stream, or one without apply_patch, has nothing to finalize.
    let mut stream = new(&ctx);
    stream
        .event(br#"{"response":{"candidates":[{"content":{"parts":[{"text":"x"}]},"finishReason":"STOP"}]}}"#)
        .unwrap();
    assert!(stream.finalize_tool_input().is_empty());
    let mut stream = new(&ResponseCtx {
        original_request: br#"{"input":"q"}"#,
        ..ctx
    });
    stream.event(text).unwrap();
    assert!(stream.finalize_tool_input().is_empty());
    assert!(!stream.tool_input_failed());

    // Buffered responses report the same failure as an error carrying Go's message.
    let err = (pair(RESPONSES, ANTIGRAVITY).unwrap().non_stream)(
        &ctx,
        br#"{"response":{"candidates":[{"content":{"parts":[{"functionCall":{"name":"apply_patch","args":{"input":5}}}]}}]}}"#,
    )
    .unwrap_err();
    assert_eq!(err.0, ck_provider::xlate::APPLY_PATCH_UPSTREAM_ERROR);
}

#[test]
fn chat_answers_carry_the_upstream_time_or_one_read_at_the_start() {
    let ctx = ResponseCtx {
        model: "m",
        original_request: b"{}",
        translated_request: b"{}",
    };
    let untimed = &br#"{"response":{"candidates":[{"content":{"parts":[{"text":"x"}]}}]}}"#[..];
    let timed =
        &br#"{"response":{"createTime":"2026-01-01T00:00:00Z","candidates":[{"content":{"parts":[{"text":"x"}]}}]}}"#[..];
    for (body, sent) in [(untimed, None), (timed, Some(1_767_225_600))] {
        let started = now();
        let mut stream = stream_translator(Format::OpenAI, ANTIGRAVITY, &ctx).unwrap();
        let mut frames = stream.event(body).unwrap();
        frames.extend(stream.event(untimed).unwrap());
        frames.extend(stream.event(b"[DONE]").unwrap());
        let buffered = (pair(Format::OpenAI, ANTIGRAVITY).unwrap().non_stream)(&ctx, body).unwrap();
        let text = String::from_utf8(frames.concat()).unwrap();
        let times: Vec<i64> = [text.as_str(), std::str::from_utf8(&buffered).unwrap()]
            .iter()
            .flat_map(|out| out.split(r#""created":"#).skip(1))
            .map(|rest| rest.split(',').next().unwrap().parse().unwrap())
            .collect();
        // Two content chunks, the closing one and the buffered body.
        assert_eq!(times.len(), 4, "{text}");
        assert!(times[..3].iter().all(|&time| time == times[0]), "{times:?}");
        for time in times {
            match sent {
                Some(sent) => assert_eq!(time, sent),
                None => assert!((started..=now()).contains(&time), "{time}"),
            }
        }
    }
}
