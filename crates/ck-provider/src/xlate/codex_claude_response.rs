//! Codex (OpenAI Responses) events -> Claude Messages responses
//! (internal/translator/codex/claude/codex_claude_response.go,
//! codex_claude_response_web_search.go).
//!
//! Function calls stream one at a time: while a call is open, unrelated events are
//! deferred and replayed once it closes, so Claude content blocks never interleave.

use std::collections::{HashMap, HashSet};

use crate::json::{self as gj, Kind, Res};

use crate::xlate::codex_claude::{short_to_original, shorten_call_id};
use crate::xlate::common::{sanitize_claude_tool_id, sse_event, trim_space};
use crate::xlate::stream::GoStream;
use crate::xlate::{Error, ResponseCtx};

mod calls;
mod non_stream;
mod web_search;
pub use non_stream::non_stream;
use non_stream::reasoning_item_text;
use web_search::web_search_blocks;

/// Joins the summary parts of one Codex reasoning item inside one thinking block.
const SUMMARY_PART_SEPARATOR: &[u8] = b"\n\n";

#[derive(Default)]
struct Call {
    call_id: Vec<u8>,
    name: Vec<u8>,
    block_index: i64,
    arguments: Vec<u8>,
    emitted: usize,
    has_delta: bool,
    emit_initial_empty_delta: bool,
    started: bool,
    done: bool,
    closed: bool,
}

#[derive(Default)]
struct State {
    original: Vec<u8>,
    has_emitted_tool_use: bool,
    block_index: i64,
    has_text_delta: bool,
    text_open: bool,
    thinking_open: bool,
    thinking_signature: Vec<u8>,
    thinking_summary_seen: bool,
    web_search_uses: HashSet<Vec<u8>>,
    web_search_results: HashSet<Vec<u8>>,
    last_web_search_id: Vec<u8>,
    /// Calls by alias key (output index, call ID, item ID); values index `calls`.
    by_key: HashMap<Vec<u8>, usize>,
    calls: Vec<Call>,
    queue: Vec<usize>,
    active: Option<usize>,
    last: Option<usize>,
    deferred: Vec<Vec<u8>>,
}

pub fn go_stream(ctx: &ResponseCtx<'_>) -> Box<dyn GoStream> {
    Box::new(State {
        original: ctx.original_request.to_vec(),
        ..Default::default()
    })
}

impl GoStream for State {
    fn line(&mut self, line: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
        Ok(self.translate(line))
    }
}

fn event(out: &mut Vec<u8>, name: &str, payload: &[u8]) {
    out.extend_from_slice(&sse_event(name, payload));
}

fn indexed(template: &[u8], index: i64) -> Vec<u8> {
    let mut payload = template.to_vec();
    gj::set_int(&mut payload, "index", index);
    payload
}

/// shouldDeferCodexStreamEvent.
fn should_defer(kind: &[u8], root: &Res<'_>) -> bool {
    match kind {
        b"error"
        | b"response.completed"
        | b"response.incomplete"
        | b"response.function_call_arguments.delta"
        | b"response.function_call_arguments.done" => false,
        b"response.output_item.added" | b"response.output_item.done" => {
            root.get("item.type").bytes().as_ref() != b"function_call"
        }
        _ => true,
    }
}

/// codexFunctionCallKeys.
fn call_keys(root: &Res<'_>, item: &Res<'_>) -> Vec<Vec<u8>> {
    let mut keys: Vec<Vec<u8>> = vec![];
    let mut add = |prefix: &[u8], value: &[u8]| {
        let key = [prefix, value].concat();
        if !keys.contains(&key) {
            keys.push(key);
        }
    };
    let output_index = root.get("output_index");
    if output_index.exists() {
        add(b"output:", &output_index.raw);
    }
    for (prefix, value) in [
        (&b"call:"[..], item.get("call_id").bytes()),
        (b"call:", root.get("call_id").bytes()),
        (b"item:", item.get("id").bytes()),
        (b"item:", root.get("item_id").bytes()),
    ] {
        if !value.is_empty() {
            add(prefix, &value);
        }
    }
    keys
}

/// codexStreamErrorToClaudeError.
fn stream_error(root: &Res<'_>) -> Vec<u8> {
    let error = root.get("error");
    let mut kind = trim_space(&error.get("type").bytes()).to_vec();
    if kind.is_empty() {
        kind = trim_space(&root.get("error_type").bytes()).to_vec();
    }
    if kind.is_empty() {
        kind = b"api_error".to_vec();
    }
    let code = trim_space(&error.get("code").bytes()).to_vec();
    let mut message = trim_space(&error.get("message").bytes()).to_vec();
    if message.is_empty() {
        message = trim_space(&root.get("message").bytes()).to_vec();
    }
    if message.is_empty() {
        message = code.clone();
    }
    if message.is_empty() {
        message = kind.clone();
    }
    if code == b"cyber_policy" || kind == b"invalid_request" {
        kind = b"invalid_request_error".to_vec();
    }
    let mut payload = br#"{"type":"error","error":{"type":"api_error","message":""}}"#.to_vec();
    gj::set_str(&mut payload, "error.type", &kind);
    gj::set_str(&mut payload, "error.message", &message);
    sse_event("error", &payload)
}

impl State {
    fn start_text(&mut self, out: &mut Vec<u8>) {
        if self.text_open {
            return;
        }
        let payload = indexed(
            br#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            self.block_index,
        );
        self.text_open = true;
        event(out, "content_block_start", &payload);
    }

    fn stop_text(&mut self, out: &mut Vec<u8>) {
        if !self.text_open {
            return;
        }
        let payload = indexed(br#"{"type":"content_block_stop","index":0}"#, self.block_index);
        self.text_open = false;
        self.block_index += 1;
        event(out, "content_block_stop", &payload);
    }

    fn start_thinking(&mut self, out: &mut Vec<u8>) {
        if self.thinking_open {
            return;
        }
        let payload = indexed(
            br#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            self.block_index,
        );
        self.thinking_open = true;
        event(out, "content_block_start", &payload);
    }

    fn thinking_delta(&mut self, text: &[u8], out: &mut Vec<u8>) {
        if text.is_empty() {
            return;
        }
        let mut payload = indexed(
            br#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":""}}"#,
            self.block_index,
        );
        gj::set_str(&mut payload, "delta.thinking", text);
        event(out, "content_block_delta", &payload);
    }

    fn finalize_thinking(&mut self, out: &mut Vec<u8>) {
        if !self.thinking_open {
            return;
        }
        if !self.thinking_signature.is_empty() {
            let mut payload = indexed(
                br#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":""}}"#,
                self.block_index,
            );
            gj::set_str(&mut payload, "delta.signature", &self.thinking_signature);
            event(out, "content_block_delta", &payload);
        }
        let payload = indexed(br#"{"type":"content_block_stop","index":0}"#, self.block_index);
        event(out, "content_block_stop", &payload);
        self.block_index += 1;
        self.thinking_open = false;
    }

    fn finalize_signature_only_thinking(&mut self, out: &mut Vec<u8>) {
        if self.thinking_signature.is_empty() {
            return;
        }
        self.start_thinking(out);
        self.finalize_thinking(out);
    }

    fn text_delta(&mut self, text: &[u8], out: &mut Vec<u8>) {
        let mut payload = indexed(
            br#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":""}}"#,
            self.block_index,
        );
        gj::set_str(&mut payload, "delta.text", text);
        event(out, "content_block_delta", &payload);
    }

    fn translate(&mut self, line: &[u8]) -> Vec<Vec<u8>> {
        let Some(rest) = line.strip_prefix(b"data:") else {
            return vec![];
        };
        let raw_event = line.to_vec();
        let root = gj::parse(trim_space(rest));
        let kind = root.get("type").bytes().into_owned();
        if self.active.is_some() && should_defer(&kind, &root) {
            self.deferred.push(raw_event);
            return vec![];
        }
        let mut out = vec![];
        match kind.as_slice() {
            b"error" => out.extend_from_slice(&stream_error(&root)),
            b"response.created" => {
                let mut payload = br#"{"type":"message_start","message":{"id":"","type":"message","role":"assistant","model":"claude-opus-4-1-20250805","stop_sequence":null,"usage":{"input_tokens":0,"output_tokens":0},"content":[],"stop_reason":null}}"#.to_vec();
                gj::set_str(&mut payload, "message.model", root.get("response.model").bytes());
                gj::set_str(&mut payload, "message.id", root.get("response.id").bytes());
                event(&mut out, "message_start", &payload);
            }
            b"response.reasoning_summary_part.added" => {
                self.stop_text(&mut out);
                // Codex splits one reasoning item into summary parts; only its
                // output_item.done carries the final signature, so one block stays open.
                if self.thinking_open {
                    self.thinking_delta(SUMMARY_PART_SEPARATOR, &mut out);
                } else {
                    self.start_thinking(&mut out);
                }
                self.thinking_summary_seen = true;
            }
            b"response.reasoning_summary_text.delta" | b"response.reasoning_text.delta" => {
                self.stop_text(&mut out);
                self.start_thinking(&mut out);
                self.thinking_delta(&root.get("delta").bytes(), &mut out);
                self.thinking_summary_seen = true;
            }
            b"response.content_part.added" => {
                self.finalize_thinking(&mut out);
                if root.get("part.type").bytes().as_ref() == b"output_text" {
                    self.start_text(&mut out);
                }
            }
            b"response.output_text.delta" => {
                self.has_text_delta = true;
                self.finalize_thinking(&mut out);
                self.start_text(&mut out);
                self.text_delta(&root.get("delta").bytes(), &mut out);
            }
            b"response.content_part.done" => {
                if root.get("part.type").bytes().as_ref() == b"output_text" {
                    self.stop_text(&mut out);
                }
            }
            b"response.completed" | b"response.incomplete" => {
                let response = root.get("response");
                self.finalize_thinking(&mut out);
                self.stop_text(&mut out);
                self.calls_from_terminal(&response, &mut out);
                self.append_deferred(&mut out);
                self.finalize_thinking(&mut out);
                self.stop_text(&mut out);
                let mut payload = br#"{"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"input_tokens":0,"output_tokens":0}}"#.to_vec();
                gj::set_str(
                    &mut payload,
                    "delta.stop_reason",
                    map_stop_reason(&stop_reason(&response), self.has_emitted_tool_use),
                );
                set_stop_sequence(&mut payload, "delta.stop_sequence", &response);
                set_usage(&mut payload, &response.get("usage"));
                event(&mut out, "message_delta", &payload);
                event(&mut out, "message_stop", br#"{"type":"message_stop"}"#);
            }
            b"response.output_item.added" => {
                let item = root.get("item");
                match item.get("type").bytes().as_ref() {
                    b"function_call" => {
                        self.finalize_thinking(&mut out);
                        self.stop_text(&mut out);
                        let call = self.record_call(&root, &item);
                        self.update_identity(call, &root, &item);
                        if !self.calls[call].name.is_empty() {
                            self.calls[call].emit_initial_empty_delta = true;
                        }
                        self.run_queue(&mut out);
                    }
                    b"reasoning" => {
                        self.stop_text(&mut out);
                        // An earlier reasoning item without output_item.done must not leak
                        // its open block into this one.
                        self.finalize_thinking(&mut out);
                        self.thinking_summary_seen = false;
                        // Fallback only: output_item.done carries the final signature.
                        self.thinking_signature = item.get("encrypted_content").bytes().into_owned();
                    }
                    _ => {}
                }
            }
            b"response.output_item.done" => {
                let item = root.get("item");
                match item.get("type").bytes().as_ref() {
                    b"message" => {
                        if self.has_text_delta {
                            return vec![out];
                        }
                        let content = item.get("content");
                        if !content.is_array() {
                            return vec![out];
                        }
                        let mut text = vec![];
                        content.each(|_, part| {
                            if part.get("type").bytes().as_ref() == b"output_text" {
                                text.extend_from_slice(&part.get("text").bytes());
                            }
                            true
                        });
                        if text.is_empty() {
                            return vec![out];
                        }
                        self.finalize_thinking(&mut out);
                        self.start_text(&mut out);
                        self.text_delta(&text, &mut out);
                        self.stop_text(&mut out);
                        self.has_text_delta = true;
                    }
                    b"function_call" => {
                        self.finalize_thinking(&mut out);
                        self.stop_text(&mut out);
                        let call = match self.call_for_event(&root, &item) {
                            Some(call) => call,
                            None => self.record_call(&root, &item),
                        };
                        self.update_identity(call, &root, &item);
                        self.update_arguments(call, &item.get("arguments").bytes(), false);
                        self.calls[call].done = true;
                        self.run_queue(&mut out);
                    }
                    b"reasoning" => {
                        self.stop_text(&mut out);
                        let signature = item.get("encrypted_content").bytes();
                        if !signature.is_empty() {
                            self.thinking_signature = signature.into_owned();
                        }
                        // Thinking text that only arrives on the done item still streams.
                        if !self.thinking_summary_seen {
                            let text = reasoning_item_text(&item);
                            if !text.is_empty() {
                                self.start_thinking(&mut out);
                                self.thinking_delta(&text, &mut out);
                                self.thinking_summary_seen = true;
                            }
                        }
                        if self.thinking_summary_seen {
                            self.finalize_thinking(&mut out);
                        } else {
                            self.finalize_signature_only_thinking(&mut out);
                        }
                        self.thinking_signature.clear();
                        self.thinking_summary_seen = false;
                    }
                    b"web_search_call" => self.web_search_result(&root, &item, &mut out),
                    _ => {}
                }
            }
            b"response.function_call_arguments.delta" | b"response.function_call_arguments.done" => {
                let delta = kind.as_slice() == b"response.function_call_arguments.delta";
                let empty = Res::default();
                let call = match self.call_for_event(&root, &empty) {
                    Some(call) => call,
                    None => self.record_call(&root, &empty),
                };
                let arguments = root.get(if delta { "delta" } else { "arguments" }).bytes();
                self.update_arguments(call, &arguments, delta);
                self.buffered_arguments(call, &mut out);
            }
            _ => {}
        }
        if self.queue.is_empty() {
            self.append_deferred(&mut out);
        }
        vec![out]
    }
}

/// codexStopReason.
fn stop_reason(response: &Res<'_>) -> Vec<u8> {
    let has_sequence = !response.get("stop_sequence").bytes().is_empty();
    let reason = response.get("stop_reason").bytes();
    if !reason.is_empty() {
        if reason.as_ref() == b"stop" && has_sequence {
            return b"stop_sequence".to_vec();
        }
        return reason.into_owned();
    }
    let incomplete = response.get("incomplete_details.reason").bytes();
    if !incomplete.is_empty() {
        return incomplete.into_owned();
    }
    if has_sequence {
        return b"stop_sequence".to_vec();
    }
    vec![]
}

/// mapCodexStopReasonToClaude.
fn map_stop_reason(reason: &[u8], has_tool_call: bool) -> Vec<u8> {
    if has_tool_call {
        return b"tool_use".to_vec();
    }
    match reason {
        b"max_tokens" | b"max_output_tokens" => b"max_tokens".to_vec(),
        b"end_turn" | b"stop_sequence" | b"pause_turn" | b"refusal" | b"model_context_window_exceeded" => {
            reason.to_vec()
        }
        b"content_filter" => b"refusal".to_vec(),
        _ => b"end_turn".to_vec(),
    }
}

/// setClaudeStopSequence.
fn set_stop_sequence(out: &mut Vec<u8>, path: &str, response: &Res<'_>) {
    let sequence = response.get("stop_sequence");
    if !sequence.bytes().is_empty() {
        gj::set_raw(out, path, &sequence.raw);
    }
}

/// extractResponsesUsage: input tokens net of cache reads and writes.
fn usage_tokens(usage: &Res<'_>) -> (i64, i64, i64, i64) {
    if !usage.exists() || usage.kind == Kind::Null {
        return (0, 0, 0, 0);
    }
    let mut input = usage.get("input_tokens").int();
    let output = usage.get("output_tokens").int();
    let cached = usage.get("input_tokens_details.cached_tokens").int();
    let mut written = usage.get("input_tokens_details.cache_write_tokens").int();
    if written <= 0 {
        written = usage.get("input_tokens_details.cache_creation_tokens").int();
    }
    let mut deduct: i64 = 0;
    if cached > 0 {
        deduct += cached;
    }
    if written > 0 {
        deduct = deduct.checked_add(written).unwrap_or(i64::MAX);
    }
    if deduct > 0 {
        input = if input >= deduct { input - deduct } else { 0 };
    }
    (input.max(0), output, cached, written)
}

/// Usage fields of message_delta and the non-stream message.
fn set_usage(out: &mut Vec<u8>, usage: &Res<'_>) {
    let (input, output, cached, written) = usage_tokens(usage);
    gj::set_int(out, "usage.input_tokens", input);
    gj::set_int(out, "usage.output_tokens", output);
    if cached > 0 {
        gj::set_int(out, "usage.cache_read_input_tokens", cached);
    }
    if written > 0 {
        gj::set_int(out, "usage.cache_creation_input_tokens", written);
    }
    // setClaudeReasoningUsage: reasoning tokens, capped at the output tokens.
    let detail = usage.get("output_tokens_details.reasoning_tokens");
    if detail.kind != Kind::Number || detail.raw.starts_with(b"-") || detail.num < 0.0 {
        return;
    }
    let output = usage.get("output_tokens").int().max(0);
    let tokens = if detail.num >= output as f64 {
        output
    } else {
        detail.int()
    };
    gj::set_int(out, "usage.output_tokens_details.thinking_tokens", tokens);
}
