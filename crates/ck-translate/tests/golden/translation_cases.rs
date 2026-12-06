use super::*;
use std::collections::HashMap;

/// upstream.claude.tool-search on: every openai-response->claude fixture, replaced by its
/// re-recording in claude_tool_search.json where Go's output changes with the switch (the
/// generator's `tool_search` mode). The rest Go produces unchanged.
#[test]
fn tool_search_goldens() {
    let read = |path: &str| -> Value { serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap() };
    let on = read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/claude_tool_search.json"
    ));
    let off = read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/pairs/openai-response-claude.json"
    ));
    let overrides: HashMap<&str, &Value> = on["fixtures"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| (f["name"].as_str().unwrap(), f))
        .collect();
    assert!(overrides.len() > 50, "fixture generation lost tool_search cases");
    let mut failures = vec![];
    let mut used = 0;
    for f in off["fixtures"].as_array().unwrap() {
        let f = overrides
            .get(f["name"].as_str().unwrap())
            .copied()
            .inspect(|_| used += 1)
            .unwrap_or(f);
        let errors = check(
            Format::OpenAIResponse,
            Format::Claude,
            f,
            f["bytes"].as_bool().unwrap_or(false),
            true,
        );
        if !errors.is_empty() {
            failures.push(format!("{}: {}", f["name"].as_str().unwrap(), errors.join("; ")));
        }
    }
    assert_eq!(used, overrides.len(), "a tool_search fixture names no pair fixture");
    assert!(
        failures.is_empty(),
        "{} fixtures failed:\n{}",
        failures.len(),
        failures[..failures.len().min(400)].join("\n")
    );
}

#[test]
fn fragmented_sse_keeps_tool_state_request_local() {
    let pair = pair(Format::OpenAI, Format::Claude).unwrap();
    let ctx = ResponseCtx {
        model: "m",
        original_request: b"{}",
        translated_request: b"{}",
        tool_search: false,
    };
    let input = b"event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":3,\"content_block\":{\"type\":\"tool_use\",\"id\":\"call-x\",\"name\":\"f\"}}\n\ndata: {\"type\":\"content_block_delta\",\"index\":3,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"x\\\":1}\"}}\r\n\r\ndata: {\"type\":\"content_block_stop\",\"index\":3}\n\n";
    for width in [1, 7, 23, input.len()] {
        let mut framer = Framer::default();
        let mut stream = (pair.stream)(&ctx);
        let mut output = Vec::new();
        for chunk in input.chunks(width) {
            for event in framer.push(chunk).unwrap() {
                output.extend(stream.event(&event).unwrap());
            }
        }
        assert_eq!(output.len(), 1);
        let raw = std::str::from_utf8(&output[0]).unwrap();
        assert!(
            raw.starts_with("data: ") && raw.ends_with("\n\n"),
            "OpenAI clients get data frames"
        );
        let value: Value = serde_json::from_str(raw.trim().strip_prefix("data: ").unwrap()).unwrap();
        assert_eq!(
            value["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"],
            "{\"x\":1}"
        );
        assert!(
            (pair.stream)(&ctx)
                .event(b"data: {\"type\":\"content_block_stop\",\"index\":3}\n\n")
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
fn openai_passthrough_is_byte_oriented() {
    // Invalid UTF-8 must neither error nor be repaired (oracle P2).
    let pair = pair(Format::OpenAI, Format::OpenAI).unwrap();
    let ctx = ResponseCtx {
        model: "m",
        original_request: b"",
        translated_request: b"",
        tool_search: false,
    };
    let mut s = (pair.stream)(&ctx);
    let out = s.event(b"data: {\"x\":\"\xff\"}\n\n").unwrap();
    assert_eq!(out, [bytes::Bytes::from_static(b"data: {\"x\":\"\xff\"}\n\n")]);
    assert!(s.event(b"data: [DONE]\n\n").unwrap().is_empty());
    assert!(s.event(b"data: {}\n\n").unwrap().is_empty(), "nothing after [DONE]");
    let body = b"{\"model\":\"m\",\"x\":\"\xff\"}";
    let req = RequestCtx {
        model: "m",
        stream: true,
        tool_search: false,
    };
    assert_eq!(
        translate_request(Format::OpenAI, Format::OpenAI, &req, body).unwrap(),
        body
    );
}

#[test]
fn registration_matches_go() {
    for upstream in [Format::Claude, Format::OpenAI] {
        let p = pair(Format::OpenAI, upstream).unwrap();
        assert!(p.count_tokens.is_none() && token_count(Format::OpenAI, upstream).is_none());
    }
    assert!(pair(Format::Claude, Format::Claude).is_none());
    // Unregistered pairs fall back to a model rewrite only.
    let ctx = RequestCtx {
        model: "new",
        stream: false,
        tool_search: false,
    };
    assert_eq!(
        translate_request(Format::Claude, Format::Claude, &ctx, br#"{"model":"old","x":"<"}"#).unwrap(),
        br#"{"model":"new","x":"<"}"#
    );
    assert_eq!(
        translate_request(Format::Claude, Format::Claude, &ctx, br#"{"model":"new"}"#).unwrap(),
        br#"{"model":"new"}"#
    );
    assert_eq!(translate_token_count(Format::Claude, Format::Claude, 5, b"raw"), b"raw");
}

#[test]
fn deeply_nested_client_bodies_translate_without_overflowing() {
    let depth = 50_000;
    let schema = [vec![b'['; depth], vec![b']'; depth]].concat();
    let body = [
        &br#"{"tools":[{"name":"t","input_schema":{"type":"object","properties":{"x":"#[..],
        &schema,
        b"}}}],\"messages\":[{\"role\":\"user\",\"content\":\"x\"}]}",
    ]
    .concat();
    let ctx = RequestCtx {
        model: "gpt-test",
        stream: false,
        tool_search: false,
    };
    let out = translate_request(Format::Claude, Format::OpenAI, &ctx, &body).unwrap();
    assert!(out.starts_with(br#"{"model":"gpt-test","messages":"#));
    assert!(out.windows(depth).any(|w| w.iter().all(|&c| c == b'[')));
}

#[test]
fn deeply_nested_upstream_bodies_translate_without_overflowing() {
    let depth = 50_000;
    let nested = [vec![b'['; depth], vec![b']'; depth]].concat();
    let rctx = ResponseCtx {
        model: "m",
        original_request: b"{}",
        translated_request: b"{}",
        tool_search: false,
    };
    // Non-stream: a Gemini body whose function-call arguments nest deeply.
    let body = [
        &br#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"f","args":{"x":"#[..],
        &nested,
        b"}}}]}}]}",
    ]
    .concat();
    let out = (pair(Format::Claude, Format::Gemini).unwrap().non_stream)(&rctx, &body).unwrap();
    assert!(out.starts_with(br#"{"id":"","type":"message""#));
    // Stream: the same payload as one upstream event.
    let mut stream = (pair(Format::OpenAI, Format::Gemini).unwrap().stream)(&rctx);
    let chunks = stream.event(&[&b"data: "[..], &body, b"\n\n"].concat()).unwrap();
    assert_eq!(chunks.len(), 1);
}

#[test]
fn deeply_nested_retained_state_translates_without_overflowing() {
    let depth = 50_000;
    let nested = [vec![b'['; depth], vec![b']'; depth]].concat();
    let deep_run = |out: &[u8]| out.windows(depth).any(|w| w.iter().all(|&c| c == b'['));
    // Responses completions echo the request's metadata (Go's Value() re-marshal) while
    // the upstream events themselves are shallow.
    let original = [&br#"{"model":"m","input":"q","metadata":{"x":"#[..], &nested, b"}}"].concat();
    let ctx = ResponseCtx {
        model: "gemini-2.5-pro",
        original_request: &original,
        translated_request: b"{}",
        tool_search: false,
    };
    let gemini = pair(Format::OpenAIResponse, Format::Gemini).unwrap();
    let mut stream = (gemini.stream)(&ctx);
    let mut out = vec![];
    for event in [
        &b"data: {\"responseId\":\"r\",\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"x\"}]}}]}\n\n"[..],
        b"data: [DONE]\n\n",
    ] {
        out.extend(stream.event(event).unwrap());
    }
    out.extend(stream.finish().unwrap());
    let completed = out
        .iter()
        .find(|f| f.starts_with(b"event: response.completed"))
        .unwrap();
    assert!(deep_run(completed));
    let body = br#"{"responseId":"r","candidates":[{"content":{"parts":[{"text":"x"}]},"finishReason":"STOP"}]}"#;
    assert!(deep_run(&(gemini.non_stream)(&ctx, body).unwrap()));

    // Tool arguments that only nest once the stream's string deltas are joined.
    let ctx = ResponseCtx {
        model: "claude-sonnet-4-5",
        original_request: br#"{"model":"m","input":"q"}"#,
        translated_request: b"{}",
        tool_search: false,
    };
    let mut stream = (pair(Format::OpenAIResponse, Format::Claude).unwrap().stream)(&ctx);
    let ev = |json: &str| format!("data: {json}\n\n").into_bytes();
    let mut out = vec![];
    out.extend(
        stream
            .event(&ev(r#"{"type":"message_start","message":{"id":"m1","model":"c"}}"#))
            .unwrap(),
    );
    out.extend(
        stream
            .event(&ev(
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t1","name":"f","input":{}}}"#,
            ))
            .unwrap(),
    );
    for part in [&b"{\"x\":"[..], &vec![b'['; depth], &vec![b']'; depth], b"}"] {
        for piece in part.chunks(5_000) {
            let delta = serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":String::from_utf8(piece.to_vec()).unwrap()}});
            out.extend(stream.event(&ev(&delta.to_string())).unwrap());
        }
    }
    for json in [
        r#"{"type":"content_block_stop","index":0}"#,
        r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":1}}"#,
        r#"{"type":"message_stop"}"#,
    ] {
        out.extend(stream.event(&ev(json)).unwrap());
    }
    out.extend(stream.finish().unwrap());
    let completed = out
        .iter()
        .find(|f| f.starts_with(b"event: response.completed"))
        .unwrap();
    assert!(deep_run(completed));
}

#[test]
fn apply_patch_failures_reach_the_stream_contract() {
    let original = br#"{"model":"m","input":"q","tools":[{"type":"custom","name":"apply_patch"}]}"#;
    let ctx = ResponseCtx {
        model: "gemini-2.5-pro",
        original_request: original,
        translated_request: b"{}",
        tool_search: false,
    };
    let pair = pair(Format::OpenAIResponse, Format::Gemini).unwrap();
    let failed = |frame: &bytes::Bytes| frame.starts_with(b"event: response.failed\ndata: ");

    // Invalid patch input: the event's frames end in response.failed, then the executor
    // stops with the 502 message.
    let mut stream = (pair.stream)(&ctx);
    let frames = stream
        .event(b"data: {\"responseId\":\"r\",\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hi\"},{\"functionCall\":{\"name\":\"apply_patch\",\"args\":{\"input\":5}}}]}}]}\n\n")
        .unwrap();
    assert!(stream.tool_input_failed());
    assert!(failed(frames.last().unwrap()), "{frames:?}");
    assert!(frames.iter().filter(|f| failed(f)).count() == 1);

    // A patch-enabled stream that ends without its terminator fails at EOF.
    let mut stream = (pair.stream)(&ctx);
    stream
        .event(b"data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"x\"}]}}]}\n\n")
        .unwrap();
    assert!(!stream.tool_input_failed());
    let frames = stream.finalize_tool_input();
    assert_eq!(frames.len(), 1);
    assert!(failed(&frames[0]));
    assert!(stream.tool_input_failed());
    assert!(stream.finalize_tool_input().is_empty(), "the failure is reported once");

    // A completed stream, or one without apply_patch, has nothing to finalize.
    let mut stream = (pair.stream)(&ctx);
    stream
        .event(b"data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"x\"}]},\"finishReason\":\"STOP\"}]}\n\n")
        .unwrap();
    assert!(stream.finalize_tool_input().is_empty());
    let plain = ResponseCtx {
        original_request: br#"{"input":"q"}"#,
        ..ctx
    };
    let mut stream = (pair.stream)(&plain);
    stream
        .event(b"data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"x\"}]}}]}\n\n")
        .unwrap();
    assert!(stream.finalize_tool_input().is_empty());
    assert!(!stream.tool_input_failed());

    // Buffered responses report the same failure as an error carrying Go's message.
    let err = (pair.non_stream)(
        &ctx,
        br#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"apply_patch","args":{"input":5}}}]}}]}"#,
    )
    .unwrap_err();
    assert_eq!(err.0, ck_provider::xlate::APPLY_PATCH_UPSTREAM_ERROR);
}
