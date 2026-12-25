//! Shortened requests that Claude Code 2.1.357 and Codex CLI 0.159.2 sent, and the whole body
//! each becomes at the Codex backend.

use ck_provider::codec::Operation;
use serde_json::{Value, json};

use crate::common::*;
use crate::support::Streams;
use crate::support::upstream::{Reply, StreamUpstream};

async fn sent(protocol: &str, body: &Value) -> Value {
    let upstream = StreamUpstream::start([Reply::sse(sse())]).await;
    let (streams, exchange) = (Streams::new(), exchange(&upstream));
    let body = body.to_string();
    let (started, id, _request) = run(&streams, &exchange, protocol, Operation::Generate, body.as_bytes(), 7).await;
    finish(&streams, started.unwrap(), id).await.0.unwrap();
    json_body(&upstream.captured()[0])
}

/// The third turn of a session with thinking on: a call, its failed result, a second call and
/// its result, with the unsigned thinking blocks an earlier answer returned.
#[tokio::test]
async fn claude_code_goes_on_after_a_failed_tool() {
    let cached = json!({"type": "ephemeral"});
    let thinking = json!({"type": "thinking", "thinking": "plan", "signature": ""});
    let schema = json!({"type": "object", "properties": {"command": {"type": "string"}},
        "required": ["command"], "additionalProperties": false});
    let body = json!({
        "model": "client-model",
        "messages": [
            {"role": "user", "content": [
                {"type": "text", "text": "<system-reminder>\nnote\n</system-reminder>"},
                {"type": "text", "text": "say hi"}]},
            {"role": "assistant", "content": [thinking,
                {"type": "tool_use", "id": "call_1", "name": "Bash", "input": {}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call_1", "is_error": true,
                "content": "<tool_use_error>InputValidationError</tool_use_error>"}]},
            {"role": "assistant", "content": [thinking, {"type": "text", "text": "again"},
                {"type": "tool_use", "id": "call_2", "name": "Bash", "input": {"command": "echo hi"}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call_2", "is_error": false,
                "content": "hi", "cache_control": cached}]}],
        "system": [
            {"type": "text", "text": "You are an agent.", "cache_control": cached},
            {"type": "text", "text": "Work toward the goal.", "cache_control": cached}],
        "tools": [{"name": "Bash", "description": "Runs a command.", "input_schema": schema}],
        "metadata": {"user_id": "{\"session_id\":\"\"}"},
        "max_tokens": 32000,
        "thinking": {"type": "adaptive", "display": "omitted"},
        "context_management": {"edits": [{"type": "clear_thinking_20251015", "keep": "all"}]},
        "output_config": {"effort": "high"},
        "stream": true});
    let mut upload = sent("anthropic", &body).await;
    upload.as_object_mut().unwrap().remove("prompt_cache_key");
    assert_eq!(
        upload,
        json!({
            "input": [
                {"type": "message", "role": "developer", "content": [
                    {"type": "input_text", "text": "You are an agent."},
                    {"type": "input_text", "text": "Work toward the goal."}]},
                {"type": "message", "role": "user", "content": [
                    {"type": "input_text", "text": "<system-reminder>\nnote\n</system-reminder>"},
                    {"type": "input_text", "text": "say hi"}]},
                {"type": "function_call", "call_id": "call_1", "name": "Bash", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "call_1",
                    "output": "Error: <tool_use_error>InputValidationError</tool_use_error>"},
                {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "again"}]},
                {"type": "function_call", "call_id": "call_2", "name": "Bash",
                    "arguments": "{\"command\":\"echo hi\"}"},
                {"type": "function_call_output", "call_id": "call_2", "output": "hi"}],
            "stream": true,
            "model": MODEL,
            "max_output_tokens": 32000,
            "metadata": {"user_id": "{\"session_id\":\"\"}"},
            "tools": [{"type": "function", "name": "Bash", "description": "Runs a command.", "parameters": schema},
                {"type": "image_generation", "output_format": "png"}],
            "reasoning": {"effort": "high"},
            "store": false,
            "parallel_tool_calls": true,
            "include": ["reasoning.encrypted_content"],
            "instructions": ""})
    );
}

/// Adaptive thinking without an effort asks Codex for `xhigh`.
#[tokio::test]
async fn adaptive_thinking_alone_asks_for_xhigh() {
    let body = json!({"model": "client-model", "max_tokens": 64, "thinking": {"type": "adaptive"},
        "messages": [{"role": "user", "content": "hi"}]});
    let upload = sent("anthropic", &body).await;
    let effort = upload["reasoning"]["effort"].as_str().unwrap();
    // The model's highest level where it has no `xhigh`.
    assert!(["xhigh", "high"].contains(&effort), "{upload}");
}

/// Codex CLI's own request goes on as it was, hosted and namespace tools included; the image
/// tool is the one the provider adds.
#[tokio::test]
async fn codex_cli_goes_through_unchanged() {
    let function = json!({"type": "function", "name": "close_agent", "description": "Close an agent.", "strict": false,
        "parameters": {"type": "object", "properties": {"target": {"type": "string"}}, "required": ["target"],
            "additionalProperties": false}});
    let mut body = json!({
        "model": "client-model",
        "instructions": "You are a coding agent.",
        "input": [
            {"type": "message", "role": "developer", "content": [
                {"type": "input_text", "text": "<skills_instructions>"},
                {"type": "input_text", "text": "<permissions instructions>"}]},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "say hi"}]}],
        "tools": [
            {"type": "function", "name": "exec_command", "description": "Runs a command.", "strict": false,
                "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}, "required": ["cmd"]}},
            {"type": "namespace", "name": "multi_agent_v1", "description": "Sub-agents.", "tools": [function]},
            {"type": "web_search", "external_web_access": false}],
        "tool_choice": "auto",
        "parallel_tool_calls": true,
        "reasoning": {"summary": "auto"},
        "store": false,
        "stream": true,
        "include": ["reasoning.encrypted_content"],
        "prompt_cache_key": "cache-1",
        "client_metadata": {"turn_id": "turn-1"}});
    let upload = sent("responses", &body).await;
    body["model"] = json!(MODEL);
    let tools = body["tools"].as_array_mut().unwrap();
    tools.push(json!({"type": "image_generation", "output_format": "png"}));
    assert_eq!(upload, body);
}
