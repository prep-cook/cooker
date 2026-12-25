//! The Devin executor on the contract arm, against the recorded Go executor fixtures its old arm
//! passed (`ck-provider/tests/device_fixtures/devin`, `ck-provider/src/devin_tests.rs`
//! `EXECUTOR_FIXTURES`): a Chat, Anthropic or Gemini client's request through the Interactions
//! request egress and the Devin steps to `GetChatMessage`, the Connect frames through the
//! Interactions response ingress and the client's egress. The upstream request is compared by
//! its bytes (the protobuf frame, with the per-request random field masked as the old test
//! does) and its headers; the client output by meaning.
//!
//! Fixtures whose client is an Interactions client stay on the old test: `/v1beta/interactions`
//! answers 501 (no Interactions client ingress), and the Devin steps the contract arm runs are
//! the same native transport those fixtures drive with an Interactions body.

#[path = "exec_devin/execution.rs"]
mod execution;
#[path = "exec_devin/fixtures.rs"]
mod fixtures;
#[path = "exec_devin/meaning.rs"]
mod meaning;
mod support;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use fixtures::{FIXTURES, check_fixture, fixture, run_fixture};
use meaning::values;
use serde_json::{Value, json};

#[tokio::test]
async fn devin_fixtures_on_the_contract_arm() {
    let mut failures = Vec::new();
    for &name in FIXTURES {
        if tokio::spawn(check_fixture(name)).await.is_err() {
            failures.push(name);
        }
    }
    assert!(failures.is_empty(), "failed fixtures: {failures:?}");
}

#[tokio::test]
async fn a_namespaced_devin_patch_uses_the_custom_call_and_canonical_usage() {
    // The same Connect envelope as the recorded Responses fixtures. Tool-call delta is
    // field 6 (id=1, name=2, arguments=3, legacy invalid_json=4); usage is field 7.
    fn field(tag: u8, bytes: &[u8]) -> Vec<u8> {
        assert!(bytes.len() < 128);
        let mut result = vec![tag, bytes.len() as u8];
        result.extend_from_slice(bytes);
        result
    }
    fn frame(to: &mut Vec<u8>, flags: u8, bytes: &[u8]) {
        to.push(flags);
        to.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        to.extend_from_slice(bytes);
    }
    for (stream, legacy) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut f = fixture("responses-apply-patch-legacy");
        f["request"]["stream"] = json!(stream);
        f["request"]["body"] = json!(json!({
            "model": f["request"]["model"], "input":"hi", "stream":stream,
            "tools":[{"type":"namespace","name":"editing","tools":[{"type":"custom","name":"apply_patch","format":{"type":"grammar","definition":"start: patch"}}]}]
        }).to_string());
        let mut body = Vec::new();
        let mut first = field(0x0a, b"call_p");
        first.extend(field(0x12, b"editing__apply_patch"));
        let tag = if legacy { 0x22 } else { 0x1a };
        first.extend(field(tag, br#"{"input":"patch"#));
        frame(&mut body, 0, &field(0x32, &first));
        let mut second = field(0x0a, b"call_p");
        second.extend(field(tag, br#"\ntext"}"#));
        frame(&mut body, 0, &field(0x32, &second));
        frame(&mut body, 0, &field(0x3a, &[0x10, 3, 0x18, 2, 0x20, 0, 0x28, 0]));
        frame(&mut body, 2, b"{}");
        f["responses"][0]["body_b64"] = json!(STANDARD.encode(body));
        let (upstream, outcome) = run_fixture(&f).await;
        assert_eq!(upstream.len(), 1);
        assert!(
            upstream[0]
                .body
                .windows(b"editing__apply_patch".len())
                .any(|w| w == b"editing__apply_patch")
        );
        if legacy {
            assert_eq!(outcome.error.unwrap().status, 502, "stream={stream}");
            continue;
        }
        assert!(outcome.error.is_none(), "{outcome:?}");
        let responses = values(&outcome.output);
        let completed = if stream {
            &responses.iter().find(|v| v["type"] == "response.completed").unwrap()["response"]
        } else {
            &responses[0]
        };
        let item = completed["output"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["call_id"] == "call_p")
            .unwrap();
        assert_eq!(item["type"], "custom_tool_call");
        assert_eq!(item["name"], "apply_patch");
        assert_eq!(item["namespace"], "editing");
        assert_eq!(item["input"], "patch\ntext");
        assert_eq!(outcome.usage.unwrap().total_tokens, Some(5));
    }
}

/// Devin reports the prompt as three disjoint counts: uncached, cache write and cache read.
/// All three are input, in every client format, buffered or streaming.
#[tokio::test]
async fn devin_cache_writes_are_input_in_every_client_format() {
    // Field 3 is the answer text; field 7 the usage: uncached 3, output 7, write 100, read 5.
    let text = [0x1a, 2, b'o', b'k'];
    let usage = [0x3a, 8, 0x10, 3, 0x18, 7, 0x20, 100, 0x28, 5];
    let mut frames = vec![0, 0, 0, 0, (text.len() + usage.len()) as u8];
    frames.extend(text.iter().chain(&usage));
    frames.extend_from_slice(&[2, 0, 0, 0, 2, b'{', b'}']);
    let claude =
        json!({"input_tokens":3, "cache_read_input_tokens":5, "cache_creation_input_tokens":100, "output_tokens":7});
    for (name, want) in [
        ("claude-nonstream", claude.clone()),
        ("claude-stream", claude),
        (
            "chat-nonstream",
            json!({"prompt_tokens":108, "completion_tokens":7, "total_tokens":115}),
        ),
        (
            "chat-stream",
            json!({"prompt_tokens":108, "completion_tokens":7, "total_tokens":115}),
        ),
        (
            "responses-nonstream",
            json!({"input_tokens":108, "output_tokens":7, "total_tokens":115}),
        ),
        (
            "responses-stream",
            json!({"input_tokens":108, "output_tokens":7, "total_tokens":115}),
        ),
        (
            "gemini-nonstream-dimension-usage",
            json!({"promptTokenCount":108, "cachedContentTokenCount":5, "totalTokenCount":115}),
        ),
        (
            "gemini-stream",
            json!({"promptTokenCount":108, "cachedContentTokenCount":5, "totalTokenCount":115}),
        ),
    ] {
        let mut f = fixture(name);
        f["responses"][0]["body_b64"] = json!(STANDARD.encode(&frames));
        // Its own session: the byte-golden test counts turns per session, process-wide.
        f["request"]["headers"] = json!([["X-Session-ID", format!("cache-write-{name}")]]);
        let (_, outcome) = run_fixture(&f).await;
        assert!(outcome.error.is_none(), "{name}: {outcome:?}");
        let client = &meaning::meaning(&values(&outcome.output))["usage"];
        for (key, value) in want.as_object().unwrap() {
            assert_eq!(&client[key], value, "{name}: {key} in {client}");
        }
        let usage = outcome.usage.expect("the attempt publishes usage");
        assert_eq!(
            (
                usage.input_tokens,
                usage.cache_read_tokens,
                usage.cache_write_tokens,
                usage.total_tokens
            ),
            (Some(108), Some(5), Some(100), Some(115)),
            "{name}"
        );
    }
}

#[tokio::test]
async fn devin_payload_rules_keep_the_original_client_protocol() {
    let mut filtered = fixture("chat-payload-rules");
    // Do not advance the same process-wide session counter as the byte-golden test.
    let mut body: Value = serde_json::from_str(filtered["request"]["body"].as_str().unwrap()).unwrap();
    body["session_id"] = json!("5941391b-9b5c-4c68-8142-0059430922c7");
    filtered["request"]["body"] = json!(body.to_string());
    let original = filtered["request"]["config"].as_str().unwrap();
    let config = original.replace(
        "name: swe-2, protocol: devin",
        "name: swe-2, protocol: devin, from-protocol: openai",
    );
    assert_ne!(config, original);
    filtered["request"]["config"] = json!(config);
    let (upstream, result) = run_fixture(&filtered).await;
    assert!(result.error.is_none(), "{result:?}");
    assert_eq!(upstream.len(), 1);
    assert!(
        upstream[0]
            .body
            .windows(b"Configured system".len())
            .any(|w| w == b"Configured system")
    );
}
