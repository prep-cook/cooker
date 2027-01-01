use super::recorded_exchanges::strings;
use super::*;

/// The Claude signature `claude_model_execute` answers with (`tests/fixtures/antigravity_go.json`).
const UPSTREAM_SIGNATURE: &str = "RXFzQ2t3SUJHQUlpUUhmYWtlLWNsYXVkZS1zaWduYXR1cmUtZm9yLWFudGlncmF2aXR5LXRlc3Rz";
/// A valid Claude signature in the double-layer form Antigravity mints and the single-layer
/// form CLIProxyAPI hands Claude clients (the `claude-antigravity/seed-cache` golden).
const DOUBLE_LAYER: &str = "RWhrS0Z3Z01FQUl5RVdOc1lYVmtaUzF6YjI1dVpYUXROQzAyR0FFPQ==";
const SINGLE_LAYER: &str = "EhkKFwgMEAIyEWNsYXVkZS1zb25uZXQtNC02GAE=";

/// An Anthropic history whose assistant turn thought "Let me think" under `signature`.
fn anthropic_history(signature: Option<&str>) -> Value {
    let mut thinking = serde_json::json!({"type": "thinking", "thinking": "Let me think"});
    if let Some(signature) = signature {
        thinking["signature"] = signature.into();
    }
    serde_json::json!({
        "model": "claude-sonnet-4-6", "max_tokens": 1024, "stream": true,
        "messages": [
            {"role": "user", "content": "q"},
            {"role": "assistant", "content": [thinking, {"type": "text", "text": "ok"}]},
            {"role": "user", "content": "more"}
        ]
    })
}

/// A Responses history whose assistant turn thought "Let me think" under `signature`, carried
/// as the reasoning item's `encrypted_content`.
fn responses_history(signature: Option<&str>) -> Value {
    let mut reasoning = serde_json::json!({
        "type": "reasoning", "id": "rs_1",
        "summary": [{"type": "summary_text", "text": "Let me think"}]
    });
    if let Some(signature) = signature {
        reasoning["encrypted_content"] = signature.into();
    }
    serde_json::json!({
        "model": "claude-sonnet-4-6", "stream": true,
        "input": [
            {"role": "user", "content": "q"},
            reasoning,
            {"role": "assistant", "content": [{"type": "output_text", "text": "ok"}]},
            {"role": "user", "content": "more"}
        ]
    })
}

/// A Responses history whose assistant turn called a tool under `signature`, carried by the
/// reasoning item a Responses client received just before the call.
fn responses_tool_history(signature: &str) -> Value {
    serde_json::json!({
        "model": "claude-sonnet-4-6", "stream": true,
        "tools": [{"type": "function", "name": "Read", "parameters": {"type": "object"}}],
        "input": [
            {"role": "user", "content": "q"},
            {"type": "reasoning", "id": "rs_r_detached_before_0", "summary": [], "encrypted_content": signature},
            {"type": "function_call", "call_id": "t1", "name": "Read", "arguments": "{\"a\":1}"},
            {"type": "function_call_output", "call_id": "t1", "output": "done"}
        ]
    })
}

/// A Gemini history whose model turn holds `part`.
fn gemini_history(part: Value) -> Value {
    serde_json::json!({
        "tools": [{"functionDeclarations": [{"name": "Read", "parameters": {"type": "object"}}]}],
        "contents": [
            {"role": "user", "parts": [{"text": "q"}]},
            {"role": "model", "parts": [part]},
            {"role": "user", "parts": [{"text": "more"}]}
        ]
    })
}

/// A Gemini thinking part signed with `signature` in Gemini's OpenAI-compatible nested field.
fn gemini_nested_thinking(signature: &str) -> Value {
    gemini_history(serde_json::json!({
        "thought": true, "text": "Let me think",
        "extra_content": {"google": {"thought_signature": signature}}
    }))
}

/// A Gemini function call signed with `signature`.
fn gemini_tool_call(signature: &str) -> Value {
    gemini_history(serde_json::json!({
        "functionCall": {"name": "Read", "args": {"a": 1}}, "thoughtSignature": signature
    }))
}

/// An Anthropic history whose assistant turn called a tool under `signature`.
fn tool_history(signature: &str) -> Value {
    serde_json::json!({
        "model": "claude-sonnet-4-6", "max_tokens": 1024, "stream": true,
        "tools": [{"name": "Read", "input_schema": {"type": "object"}}],
        "messages": [
            {"role": "user", "content": "q"},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "t1", "name": "Read", "input": {"a": 1}, "signature": signature}
            ]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "done"}]}
        ]
    })
}

/// Sends `payload` from `source` to a Claude model and returns the thought signatures of the
/// upload, in order.
async fn sent_signatures(source: &str, payload: &Value) -> Vec<String> {
    let mut s = scenario("claude_stream_claude_model");
    s["source"] = source.into();
    s["payload"] = payload.to_string().into();
    let streams = Streams::new();
    let run = run(&streams, &s).await;
    let started = run.started.expect("the upstream answers");
    let (outcome, ..) = produce(&streams, started).await;
    outcome.expect("the answer completes");
    let body = String::from_utf8(run.captured[0].body.clone()).unwrap();
    strings(&body, &["thoughtSignature"])
}

/// Ruling 68: signed thinking goes back upstream exactly as the client holds it, byte for byte,
/// on every client protocol that carries it (Chat carries none); CLIProxyAPI would wrap the
/// single-layer form. Only CLIProxyAPI's legacy `<group>#` prefix comes off. Thinking without a
/// Claude signature is dropped, as CLIProxyAPI and OmniRoute both drop it, and no cached
/// signature fills the gap. A tool-call signature a Gemini or Responses client replays itself is
/// withheld, since no producer proves who minted it (stored history: `ck-translate`
/// `history_tests`); the Anthropic path still sends it, an open conflict.
#[tokio::test]
async fn signed_thinking_goes_upstream_as_the_client_holds_it() {
    let prefixed = format!("claude#{SINGLE_LAYER}");
    let padded = format!(" \n{SINGLE_LAYER}\r\n");
    let padded_sent = [padded.as_str()];
    let rows: Vec<(&str, Value, &[&str])> = vec![
        ("claude", anthropic_history(Some(DOUBLE_LAYER)), &[DOUBLE_LAYER]),
        ("claude", anthropic_history(Some(SINGLE_LAYER)), &[SINGLE_LAYER]),
        ("claude", anthropic_history(Some(&prefixed)), &[SINGLE_LAYER]),
        ("claude", anthropic_history(Some("opaque-signature")), &[]),
        ("claude", anthropic_history(None), &[]),
        ("claude", tool_history(DOUBLE_LAYER), &[DOUBLE_LAYER]),
        ("claude", tool_history(SINGLE_LAYER), &[SINGLE_LAYER]),
        ("claude", tool_history(&prefixed), &[SINGLE_LAYER]),
        (
            "openai-response",
            responses_history(Some(DOUBLE_LAYER)),
            &[DOUBLE_LAYER],
        ),
        (
            "openai-response",
            responses_history(Some(SINGLE_LAYER)),
            &[SINGLE_LAYER],
        ),
        ("openai-response", responses_history(Some(&prefixed)), &[SINGLE_LAYER]),
        ("openai-response", responses_history(Some("opaque-signature")), &[]),
        ("openai-response", responses_history(None), &[]),
        ("openai-response", responses_history(Some(&padded)), &padded_sent),
        ("openai-response", responses_tool_history(DOUBLE_LAYER), &[]),
        ("openai-response", responses_tool_history(SINGLE_LAYER), &[]),
        ("gemini", gemini_nested_thinking(DOUBLE_LAYER), &[DOUBLE_LAYER]),
        ("gemini", gemini_nested_thinking(SINGLE_LAYER), &[SINGLE_LAYER]),
        ("gemini", gemini_nested_thinking(&padded), &padded_sent),
        ("gemini", gemini_tool_call(DOUBLE_LAYER), &[]),
        ("claude", anthropic_history(Some(&padded)), &padded_sent),
    ];
    for (source, payload, want) in rows {
        assert_eq!(sent_signatures(source, &payload).await, want, "{source}: {payload}");
    }
}

/// Ruling 68: the client receives a Claude model's thinking and tool-call signatures as the
/// upstream sent them, buffered or streamed, and a later turn that drops the signature does
/// not get it back from a cache.
#[tokio::test]
async fn upstream_signatures_reach_the_client_unchanged_and_no_cache_restores_them() {
    for name in ["claude_model_execute", "claude_stream_claude_model"] {
        let mut s = scenario(name);
        let body = s["upstream"]["body"].as_str().unwrap().replace(
            r#"{"functionCall":{"id":"toolu_01""#,
            &format!(r#"{{"thoughtSignature":"{DOUBLE_LAYER}","functionCall":{{"id":"toolu_01""#),
        );
        s["upstream"]["body"] = body.into();
        let streams = Streams::new();
        let run = run(&streams, &s).await;
        let Run {
            started,
            client,
            operation,
            streaming,
            ..
        } = run;
        let (outcome, _, mut owner) = produce(&streams, started.expect("the upstream answers")).await;
        outcome.expect("the answer completes");
        let delivered = delivered(&streams, &mut owner, client, operation, streaming);
        assert_eq!(
            strings(&delivered, &["signature"]),
            [UPSTREAM_SIGNATURE, DOUBLE_LAYER],
            "{name}: {delivered}"
        );
    }
    assert_eq!(
        sent_signatures("claude", &anthropic_history(None)).await,
        Vec::<String>::new()
    );
}

/// Ruling 68 on a Responses client: reasoning items carry the upstream's thinking and tool-call
/// signatures in `encrypted_content` as sent, buffered or streamed, so the client can return
/// them unchanged on the next turn.
#[tokio::test]
async fn a_responses_client_receives_the_upstream_signatures_as_sent() {
    // The second signature keeps the whitespace the upstream sent around it.
    let padded = format!(" \n{DOUBLE_LAYER}\r\n");
    for (stream, call_signature) in [
        (false, DOUBLE_LAYER),
        (true, DOUBLE_LAYER),
        (false, padded.as_str()),
        (true, padded.as_str()),
    ] {
        let mut s = scenario("claude_stream_claude_model");
        s["source"] = "openai-response".into();
        let escaped = serde_json::to_string(call_signature).unwrap();
        let body = s["upstream"]["body"].as_str().unwrap().replace(
            r#"{"functionCall":{"id":"toolu_01""#,
            &format!(r#"{{"thoughtSignature":{escaped},"functionCall":{{"id":"toolu_01""#),
        );
        s["upstream"]["body"] = body.into();
        let mut payload = serde_json::json!({
            "model": "claude-sonnet-4-6", "input": "q", "stream": stream,
            "tools": [{"type": "function", "name": "calc", "parameters": {"type": "object"}}]
        });
        if !stream {
            payload.as_object_mut().unwrap().remove("stream");
            s["op"] = "execute".into();
        }
        s["payload"] = payload.to_string().into();
        let streams = Streams::new();
        let Run {
            started,
            client,
            operation,
            streaming,
            _upstream,
            ..
        } = run(&streams, &s).await;
        let (outcome, _, mut owner) = produce(&streams, started.expect("the upstream answers")).await;
        outcome.expect("the answer completes");
        let delivered = delivered(&streams, &mut owner, client, operation, streaming);
        let mut got = strings(&delivered, &["encrypted_content"]);
        // A streamed item repeats its value in the added, done and completed events.
        let mut seen = std::collections::HashSet::new();
        got.retain(|v| seen.insert(v.clone()));
        assert_eq!(
            got,
            [UPSTREAM_SIGNATURE, call_signature],
            "stream {stream}: {delivered}"
        );
    }
}

#[tokio::test]
async fn reasoning_claude_antigravity_withholds_other_makers() {
    let signatures: Value = serde_json::from_str(include_str!("../fixtures/reasoning-signatures.json")).unwrap();
    for signature in signatures.as_object().unwrap().values() {
        assert!(
            sent_signatures("claude", &anthropic_history(signature.as_str()))
                .await
                .is_empty()
        );
    }
}
