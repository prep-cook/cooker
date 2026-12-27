use super::*;

const CACHED: &str = r#"[{"type":"thinking","thinking":"plan","signature":"sig-1"},{"type":"text","text":"Calling."},{"type":"tool_use","id":"toolu_1","name":"read","input":{"path":"a"}}]"#;

#[test]
fn restore_replaces_only_the_matching_unsigned_assistant_turn() {
    // Expected shapes from kimi_thinking_replay_test.go.
    let body = r#"{"messages":[{"role":"user","content":"hi"},{"role":"assistant","content":[{"type":"text","text":"Calling."},{"type":"tool_use","id":"toolu_1","name":"read","input":{"path":"a"}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"x"}]}]}"#;
    let restored = restore_turn(body.as_bytes(), CACHED.as_bytes()).unwrap();
    assert_eq!(gj::get(&restored, "messages.1.content").raw(), CACHED.as_bytes());
    // Already carrying thinking: left alone.
    let with_thinking = gj::try_set_raw(body.as_bytes(), "messages.1.content", CACHED).unwrap();
    assert!(restore_turn(&with_thinking, CACHED.as_bytes()).is_none());
    // Different tool input: not the same turn.
    let other = body.replace(r#""path":"a""#, r#""path":"b""#);
    assert!(restore_turn(other.as_bytes(), CACHED.as_bytes()).is_none());
    // Go EqualFold on the role: "ASSISTANT" still matches.
    let upper = body.replace(r#""role":"assistant""#, r#""role":" ASSISTANT ""#);
    assert!(restore_turn(upper.as_bytes(), CACHED.as_bytes()).is_some());
}

#[test]
fn execution_session_follows_claude_code_session_and_skips_caller_isolation() {
    // codexReasoningReplaySessionKey: Claude Code session, then the execution session
    // (not isolated per caller key), then payload and header keys.
    let fx = serde_json::json!({"request": {"body": "{}", "source": "claude", "model": "kimi-k3"}});
    let mut req = crate::kimi_fixture::request(&fx, "");
    req.headers.insert("session_id", "s1".parse().unwrap());
    assert_eq!(session_key(&req, b"{}"), "", "header sessions need a caller key");
    req.execution_session = Some(" e1 ".into());
    assert_eq!(session_key(&req, b"{}"), "execution:e1");
    // A Claude Code session wins over the execution session and is caller-isolated.
    req.headers.insert("X-Claude-Code-Session-Id", "cc".parse().unwrap());
    assert_eq!(session_key(&req, b"{}"), "");
    req.caller.principal = "k".into();
    let key = session_key(&req, b"{}");
    assert!(
        key.starts_with("caller:") && key.ends_with(":claude:cc:agent:main"),
        "{key}"
    );
}

#[test]
fn accumulator_rebuilds_blocks_and_rejects_unknown_deltas() {
    let events = [
        r#"data: {"type":"message_start","message":{}}"#,
        r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}"#,
        r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"pl"}}"#,
        r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"an"}}"#,
        r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-1"}}"#,
        r#"data: {"type":"content_block_stop","index":0}"#,
        r#"data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"read","input":{}}}"#,
        r#"data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}"#,
        r#"data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"\"a\"}"}}"#,
        r#"data: {"type":"content_block_stop","index":1}"#,
        r#"data: {"type":"message_stop"}"#,
    ];
    let mut acc = Accumulator::default();
    for event in events {
        acc.observe(format!("event: x\n{event}\n\n").as_bytes());
    }
    assert_eq!(
            acc.content().unwrap(),
            br#"[{"type":"thinking","thinking":"plan","signature":"sig-1"},{"type":"tool_use","id":"toolu_1","name":"read","input":{"path":"a"}}]"#
        );
    let mut acc = Accumulator::default();
    for event in &events[..3] {
        acc.observe(event.as_bytes());
    }
    acc.observe(br#"data: {"type":"content_block_delta","index":0,"delta":{"type":"citations_delta"}}"#);
    for event in &events[3..] {
        acc.observe(event.as_bytes());
    }
    assert!(acc.content().is_none(), "unknown delta abandons the stream");
}

/// A target that records what the wrapper asked of it.
#[derive(Clone)]
struct Recorder {
    log: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    applied: bool,
}

impl ReplayTarget for Recorder {
    fn store(&self, content: &[u8]) {
        self.log
            .lock()
            .unwrap()
            .push(format!("store {}", String::from_utf8_lossy(content)));
    }
    fn clear(&self) {
        self.log.lock().unwrap().push("clear".into());
    }
    fn applied(&self) -> bool {
        self.applied
    }
}

async fn run(events: Vec<Result<&'static str, ()>>, applied: bool) -> (usize, Vec<String>) {
    let target = Recorder {
        log: Default::default(),
        applied,
    };
    let items = events.into_iter().map(|e| match e {
        Ok(text) => Ok(bytes::Bytes::from_static(text.as_bytes())),
        Err(()) => Err(crate::exec::ExecError::local(
            502,
            crate::exec::FailureScope::Transport,
            "x",
        )),
    });
    let out: Vec<_> = wrap_stream(futures_util::stream::iter(items).boxed(), target.clone())
        .collect()
        .await;
    let log = target.log.lock().unwrap().clone();
    (out.len(), log)
}

#[tokio::test]
async fn wrapper_stores_complete_content_and_clears_only_applied_errors() {
    // wrapThinkingReplayStream: every item is forwarded; an error item stops caching;
    // a clean end caches complete content, else clears applied replay after an
    // upstream `error` event.
    let start = "data: {\"type\":\"message_start\",\"message\":{}}\n\n";
    let block = "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"hi\"}}\n\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n";
    let stop = "data: {\"type\":\"message_stop\"}\n\n";
    let error = "data: {\"type\":\"error\",\"error\":{}}\n\n";
    assert_eq!(
        run(vec![Ok(start), Ok(block), Ok(stop)], false).await,
        (3, vec![r#"store [{"type":"text","text":"hi"}]"#.to_owned()])
    );
    assert_eq!(run(vec![Ok(start), Ok(block), Err(())], true).await, (3, vec![]));
    assert_eq!(
        run(vec![Ok(start), Ok(error)], true).await,
        (2, vec!["clear".to_owned()])
    );
    assert_eq!(run(vec![Ok(start), Ok(error)], false).await, (2, vec![]));
}

#[test]
fn cached_turns_are_restored_as_one_after_another_would_be() {
    let turn = |thought: &str| {
        format!(
            r#"[{{"type":"thinking","thinking":"{thought}","signature":"s"}},{{"type":"tool_use","id":"t","name":"f","input":{{}}}}]"#
        )
    };
    let bare = r#"[{"type":"tool_use","id":"t","name":"f","input":{}}]"#;
    let message = |content: &str| format!(r#"{{"role":"assistant","content":{content}}}"#);
    let body = |first: &str, last: &str| format!(r#"{{"messages":[{},{}]}}"#, message(first), message(last));
    // Two cached turns with the same non-thinking parts: the first takes the latest
    // message, the second the one before it.
    let restored = restore_turns(body(bare, bare).as_bytes(), &[turn("a"), turn("b")]).unwrap();
    assert_eq!(restored, body(&turn("b"), &turn("a")).into_bytes());
    // A later message already equal to the cached turn ends its search.
    assert!(restore_turns(body(bare, &turn("a")).as_bytes(), &[turn("a")]).is_none());
}

/// A long history against a large cached turn: the cached turn is read once, not once for
/// each assistant message.
#[test]
fn a_long_history_reads_the_cached_turn_once() {
    let call = r#"{"type":"tool_use","id":"t","name":"f","input":{}}"#;
    let text = "x".repeat(1 << 20);
    let cached =
        format!(r#"[{{"type":"thinking","thinking":"p","signature":"s"}},{{"type":"text","text":"{text}"}},{call}]"#);
    let bare = format!(r#"[{{"type":"text","text":"{text}"}},{call}]"#);
    let later = r#",{"role":"assistant","content":"y"}"#.repeat(100_000);
    let body = format!(r#"{{"messages":[{{"role":"assistant","content":{bare}}}{later}]}}"#);
    let restored = restore_turn(body.as_bytes(), cached.as_bytes()).unwrap();
    assert!(restored == body.replacen(&bare, &cached, 1).into_bytes());
}
