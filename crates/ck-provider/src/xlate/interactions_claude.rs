//! Claude Messages client, Gemini Interactions upstream (internal/translator/interactions/claude):
//! ConvertClaudeRequestToInteractions (and its WithCompat variant),
//! ConvertInteractionsResponseToClaude and its NonStream.

use std::collections::HashMap;

use crate::json::{self as gj, Kind, Res};

use crate::xlate::common::{
    UserTurnDrops, align_claude_tool_results, claude_message_system_reminder_text, go_lower, now_nanos, trim_space,
};
use crate::xlate::gemini_interactions::first_existing;
use crate::xlate::openai_interactions::first_nonblank;
use crate::xlate::stream::GoStream;
use crate::xlate::{Error, Registered, RequestCtx, ResponseCtx};

mod request;
use request::{convert, string};

pub static PAIR: Registered = registered!(
    Claude -> Interactions,
    request: |ctx, body| convert(ctx.model, body, ctx.stream, false),
    non_stream: non_stream,
    go_stream: go_stream,
    token_count: None,
);

/// ConvertClaudeRequestToInteractionsWithCompat: empty thinking blocks are kept.
pub fn request_with_compat(ctx: &RequestCtx<'_>, body: &[u8]) -> Result<Vec<u8>, Error> {
    convert(ctx.model, body, ctx.stream, true)
}

/// claudeText: a string, a `text` field, or the newline-joined texts of an array.
fn claude_text(value: &Res<'_>) -> Vec<u8> {
    if !value.exists() {
        return vec![];
    }
    if value.kind == Kind::String {
        return string(value);
    }
    let text = value.get("text");
    if text.exists() {
        return string(&text);
    }
    let mut out = vec![];
    if value.is_array() {
        value.each(|_, item| {
            let text = claude_text(&item);
            if !text.is_empty() {
                if !out.is_empty() {
                    out.push(b'\n');
                }
                out.extend_from_slice(&text);
            }
            true
        });
    }
    out
}

// ---------------------------------------------------------------------------------------
// Responses

/// `event: <event>\ndata: <payload>\n\n\n` (common.AppendSSEEventBytes with three newlines).
fn claude_event(event: &str, payload: &[u8]) -> Vec<u8> {
    let mut out = crate::xlate::common::sse_event(event, payload);
    out.push(b'\n');
    out
}

/// interactionsSSEPayload.
fn sse_payload(raw: &[u8]) -> Vec<u8> {
    let trimmed = trim_space(raw);
    if trimmed.is_empty() || trimmed == b"[DONE]" {
        return trimmed.to_vec();
    }
    if let Some(rest) = trimmed.strip_prefix(b"data:") {
        return trim_space(rest).to_vec();
    }
    let lines: Vec<&[u8]> = trimmed
        .split(|&c| c == b'\n')
        .filter_map(|line| trim_space(line).strip_prefix(b"data:").map(trim_space))
        .collect();
    if lines.is_empty() {
        trimmed.to_vec()
    } else {
        lines.join(&b'\n')
    }
}

/// translatorcommon.InteractionsUsage.
fn interactions_usage<'a>(root: &Res<'a>) -> Res<'a> {
    first_existing(
        root,
        &[
            "interaction.usage",
            "usage",
            "metadata.total_usage",
            "metadata.usage",
            "interaction.metadata.total_usage",
            "interaction.metadata.usage",
        ],
    )
}

/// setClaudeUsageFromInteractions.
fn set_claude_usage(out: &mut Vec<u8>, path: &str, usage: &Res<'_>) {
    if !usage.exists() {
        return;
    }
    let value = |paths: &[&str]| {
        let v = first_existing(usage, paths);
        v.exists().then(|| v.int())
    };
    let output = value(&["output_tokens", "total_output_tokens"]);
    let cached = value(&[
        "cache_read_input_tokens",
        "cache_read_tokens",
        "cached_tokens",
        "total_cached_tokens",
    ])
    .filter(|&v| v > 0);
    let cache_write = value(&[
        "cache_creation_input_tokens",
        "cache_creation_tokens",
        "cache_write_tokens",
    ])
    .filter(|&v| v > 0);
    let total_cache = cached.unwrap_or(0).wrapping_add(cache_write.unwrap_or(0));
    let input = if usage.get("input_tokens").exists() {
        Some(usage.get("input_tokens").int())
    } else {
        value(&["total_input_tokens", "prompt_tokens"]).map(|total| {
            if total >= total_cache {
                total.wrapping_sub(total_cache)
            } else {
                0
            }
        })
    };
    if let Some(input) = input {
        gj::set_int(out, &format!("{path}.input_tokens"), input);
    }
    if let Some(output) = output {
        gj::set_int(out, &format!("{path}.output_tokens"), output);
    }
    if let Some(cached) = cached {
        gj::set_int(out, &format!("{path}.cache_read_input_tokens"), cached);
    }
    if let Some(write) = cache_write {
        gj::set_int(out, &format!("{path}.cache_creation_input_tokens"), write);
    }
}

/// interactionsContentTexts.
fn content_texts(content: &Res<'_>) -> Vec<Vec<u8>> {
    if content.kind == Kind::String {
        return vec![string(content)];
    }
    let mut out = vec![];
    content.each(|_, part| {
        let text = first_nonblank(&[&part.get("text").bytes(), &part.get("content.text").bytes()]);
        if !text.is_empty() {
            out.push(text);
        }
        true
    });
    out
}

/// interactionsToolID.
fn tool_id(step: &Res<'_>) -> Vec<u8> {
    first_nonblank(&[
        &step.get("call_id").bytes(),
        &step.get("id").bytes(),
        &step.get("tool_use_id").bytes(),
        b"toolu_interactions",
    ])
}

/// interactionsSignature.
fn signature(step: &Res<'_>) -> Vec<u8> {
    first_nonblank(&[
        &step.get("signature").bytes(),
        &step.get("thought_signature").bytes(),
        &step.get("thoughtSignature").bytes(),
        &step.get("extra_content.google.thought_signature").bytes(),
    ])
}

/// Whether an interaction ended on its token limit.
fn hit_limit(interaction: &Res<'_>, root: &Res<'_>) -> bool {
    let status = first_nonblank(&[&interaction.get("status").bytes(), &root.get("status").bytes()]);
    let reason = first_nonblank(&[
        &interaction.get("finish_reason").bytes(),
        &root.get("finish_reason").bytes(),
    ]);
    status == b"incomplete" || reason == b"length" || reason == b"max_tokens"
}

/// ConvertInteractionsResponseToClaudeNonStream.
fn non_stream(ctx: &ResponseCtx<'_>, body: &[u8]) -> Result<Vec<u8>, Error> {
    let root = gj::parse(body);
    let nested = root.get("interaction");
    let interaction = if nested.exists() { nested } else { root.clone() };
    let mut out = br#"{"id":"","type":"message","role":"assistant","model":"","content":[],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":0,"output_tokens":0}}"#.to_vec();
    let fallback = format!("msg_{}", now_nanos()).into_bytes();
    gj::set_str(
        &mut out,
        "id",
        first_nonblank(&[&interaction.get("id").bytes(), &root.get("id").bytes(), &fallback]),
    );
    gj::set_str(
        &mut out,
        "model",
        first_nonblank(&[&interaction.get("model").bytes(), ctx.model.as_bytes()]),
    );
    let mut steps = interaction.get("steps");
    if !steps.exists() {
        steps = root.get("steps");
    }
    let mut saw_tool_call = false;
    let mut blocks = vec![];
    steps.each(|_, step| {
        match step.get("type").bytes().as_ref() {
            b"thought" => {
                for text in content_texts(&step.get("content")) {
                    let mut block = br#"{"type":"thinking","thinking":""}"#.to_vec();
                    gj::set_str(&mut block, "thinking", &text);
                    let sig = signature(&step);
                    if !sig.is_empty() {
                        gj::set_str(&mut block, "signature", &sig);
                    }
                    blocks.push(block);
                }
            }
            b"function_call" => {
                saw_tool_call = true;
                let mut block = br#"{"type":"tool_use","id":"","name":"","input":{}}"#.to_vec();
                gj::set_str(&mut block, "id", tool_id(&step));
                gj::set_str(&mut block, "name", step.get("name").bytes());
                let sig = signature(&step);
                if !sig.is_empty() {
                    gj::set_str(&mut block, "signature", &sig);
                }
                let args = first_existing(&step, &["arguments", "args"]);
                if args.is_object() {
                    gj::set_raw(&mut block, "input", &args.raw);
                }
                blocks.push(block);
            }
            _ => {
                for text in content_texts(&step.get("content")) {
                    let mut block = br#"{"type":"text","text":""}"#.to_vec();
                    gj::set_str(&mut block, "text", &text);
                    blocks.push(block);
                }
            }
        }
        true
    });
    gj::set_items(&mut out, "content", &blocks);
    if saw_tool_call {
        gj::set_str(&mut out, "stop_reason", "tool_use");
    }
    if hit_limit(&interaction, &root) {
        gj::set_str(&mut out, "stop_reason", "max_tokens");
    }
    set_claude_usage(&mut out, "usage", &interactions_usage(&root));
    Ok(out)
}

/// interactionsToClaudeStreamState. Go also records each step's type; nothing reads it.
#[derive(Default)]
struct State {
    request_model: Vec<u8>,
    id: Vec<u8>,
    model: Vec<u8>,
    started: bool,
    active: bool,
    active_type: &'static str,
    block_index: i64,
    saw_tool_call: bool,
    completed: bool,
    stopped: bool,
    done: bool,
    names: HashMap<i64, Vec<u8>>,
    ids: HashMap<i64, Vec<u8>>,
    signatures: HashMap<i64, Vec<u8>>,
}

fn go_stream(ctx: &ResponseCtx<'_>) -> Box<dyn GoStream> {
    Box::new(State {
        request_model: ctx.model.as_bytes().to_vec(),
        model: ctx.model.as_bytes().to_vec(),
        ..State::default()
    })
}

impl State {
    /// appendClaudeMessageStart.
    fn message_start(&mut self, out: &mut Vec<Vec<u8>>) {
        if self.started {
            return;
        }
        let mut message = br#"{"type":"message_start","message":{"id":"","type":"message","role":"assistant","content":[],"model":"","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":0,"output_tokens":0}}}"#.to_vec();
        let fallback = format!("msg_{}", now_nanos()).into_bytes();
        gj::set_str(&mut message, "message.id", first_nonblank(&[&self.id, &fallback]));
        gj::set_str(&mut message, "message.model", &self.model);
        self.started = true;
        out.push(claude_event("message_start", &message));
    }

    /// appendClaudeContentBlockStop.
    fn block_stop(&mut self, out: &mut Vec<Vec<u8>>) {
        if !self.active {
            return;
        }
        let mut stop = br#"{"type":"content_block_stop","index":0}"#.to_vec();
        gj::set_int(&mut stop, "index", self.block_index);
        out.push(claude_event("content_block_stop", &stop));
        self.active = false;
        self.active_type = "";
        self.block_index += 1;
    }

    /// appendClaudeContentBlockStart (and ensureClaudeContentBlock).
    fn block_start(&mut self, kind: &'static str, out: &mut Vec<Vec<u8>>) {
        if self.active && self.active_type == kind {
            return;
        }
        self.block_stop(out);
        let mut block = if kind == "thinking" {
            br#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#.to_vec()
        } else {
            br#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#.to_vec()
        };
        gj::set_int(&mut block, "index", self.block_index);
        self.active = true;
        self.active_type = kind;
        out.push(claude_event("content_block_start", &block));
    }

    /// appendClaudeToolBlockStart.
    fn tool_block_start(&mut self, step_index: i64, out: &mut Vec<Vec<u8>>) {
        self.block_stop(out);
        let mut block = br#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"","name":"","input":{}}}"#.to_vec();
        gj::set_int(&mut block, "index", self.block_index);
        let fallback = format!("toolu_{step_index}").into_bytes();
        let id = self.ids.get(&step_index).cloned().unwrap_or_default();
        gj::set_str(&mut block, "content_block.id", first_nonblank(&[&id, &fallback]));
        gj::set_str(
            &mut block,
            "content_block.name",
            self.names.get(&step_index).cloned().unwrap_or_default(),
        );
        let sig = self.signatures.get(&step_index).cloned().unwrap_or_default();
        if !sig.is_empty() {
            gj::set_str(&mut block, "content_block.signature", &sig);
        }
        self.active = true;
        self.active_type = "tool_use";
        out.push(claude_event("content_block_start", &block));
    }

    /// appendClaudeContentDelta.
    fn content_delta(&self, kind: &str, field: &str, value: &[u8], out: &mut Vec<Vec<u8>>) {
        if value.is_empty() && kind != "input_json_delta" {
            return;
        }
        let mut delta = br#"{"type":"content_block_delta","index":0,"delta":{"type":""}}"#.to_vec();
        gj::set_int(&mut delta, "index", self.block_index);
        gj::set_str(&mut delta, "delta.type", kind);
        gj::set_str(&mut delta, &format!("delta.{field}"), value);
        out.push(claude_event("content_block_delta", &delta));
    }

    /// appendClaudeMessageDelta.
    fn message_delta(&mut self, root: &Res<'_>, out: &mut Vec<Vec<u8>>) {
        if self.completed {
            return;
        }
        self.message_start(out);
        self.block_stop(out);
        let mut payload = br#"{"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"input_tokens":0,"output_tokens":0}}"#.to_vec();
        if self.saw_tool_call {
            gj::set_str(&mut payload, "delta.stop_reason", "tool_use");
        }
        if hit_limit(&root.get("interaction"), root) {
            gj::set_str(&mut payload, "delta.stop_reason", "max_tokens");
        }
        set_claude_usage(&mut payload, "usage", &interactions_usage(root));
        out.push(claude_event("message_delta", &payload));
        self.completed = true;
    }

    /// appendClaudeMessageStop.
    fn message_stop(&mut self, out: &mut Vec<Vec<u8>>) {
        if self.done {
            return;
        }
        self.block_stop(out);
        if !self.completed {
            self.message_delta(&Res::default(), out);
        }
        if !self.stopped {
            out.push(claude_event("message_stop", br#"{"type":"message_stop"}"#));
            self.stopped = true;
        }
        self.done = true;
    }

    /// interactionsStepStartToClaude.
    fn step_start(&mut self, root: &Res<'_>, out: &mut Vec<Vec<u8>>) {
        self.message_start(out);
        self.block_stop(out);
        let index = root.get("index").int();
        let step = root.get("step");
        match step.get("type").bytes().as_ref() {
            b"function_call" => {
                self.saw_tool_call = true;
                self.names.insert(index, string(&step.get("name")));
                self.ids.insert(index, tool_id(&step));
                self.signatures.insert(index, signature(&step));
                self.tool_block_start(index, out);
            }
            b"thought" => self.block_start("thinking", out),
            _ => self.block_start("text", out),
        }
    }

    /// interactionsStepDeltaToClaude.
    fn step_delta(&mut self, root: &Res<'_>, out: &mut Vec<Vec<u8>>) {
        let index = root.get("index").int();
        let delta = root.get("delta");
        match delta.get("type").bytes().as_ref() {
            b"thought_summary" => {
                self.message_start(out);
                self.block_start("thinking", out);
                let text = first_nonblank(&[&delta.get("content.text").bytes(), &delta.get("text").bytes()]);
                self.content_delta("thinking_delta", "thinking", &text, out);
            }
            b"thought_signature" => {
                if self.active && self.active_type == "thinking" {
                    self.content_delta("signature_delta", "signature", &delta.get("signature").bytes(), out);
                }
            }
            b"arguments_delta" => {
                self.message_start(out);
                if !self.active || self.active_type != "tool_use" {
                    self.block_stop(out);
                    if self.names.get(&index).is_none_or(|n| n.is_empty()) {
                        self.names.insert(index, string(&root.get("step.name")));
                    }
                    if self.ids.get(&index).is_none_or(|n| n.is_empty()) {
                        self.ids.insert(index, format!("toolu_{index}").into_bytes());
                    }
                    self.tool_block_start(index, out);
                }
                self.content_delta("input_json_delta", "partial_json", &delta.get("arguments").bytes(), out);
            }
            _ => {
                self.message_start(out);
                self.block_start("text", out);
                self.content_delta("text_delta", "text", &delta.get("text").bytes(), out);
            }
        }
    }

    /// appendClaudeError.
    fn error(&mut self, root: &Res<'_>, out: &mut Vec<Vec<u8>>) {
        self.block_stop(out);
        let mut error = root.get("error");
        if !error.exists() {
            error = root.get("interaction.error");
        }
        let mut message = string(&error.get("message"));
        if message.is_empty() {
            message = b"upstream error occurred".to_vec();
        }
        let mut kind = string(&error.get("type"));
        if kind.is_empty() {
            kind = b"api_error".to_vec();
        }
        let mut payload = br#"{"type":"error","error":{"type":"","message":""}}"#.to_vec();
        gj::set_str(&mut payload, "error.type", &kind);
        gj::set_str(&mut payload, "error.message", &message);
        out.push(claude_event("error", &payload));
    }
}

impl GoStream for State {
    /// ConvertInteractionsResponseToClaude.
    fn line(&mut self, line: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
        let payload = sse_payload(line);
        let mut out = vec![];
        if payload.is_empty() {
            return Ok(out);
        }
        if payload == b"[DONE]" {
            self.message_stop(&mut out);
            return Ok(out);
        }
        let root = gj::parse(&payload);
        if !root.exists() {
            return Ok(out);
        }
        match root.get("event_type").bytes().as_ref() {
            b"interaction.created" => {
                let interaction = root.get("interaction");
                self.id = first_nonblank(&[&interaction.get("id").bytes(), &self.id]);
                self.model = first_nonblank(&[&interaction.get("model").bytes(), &self.model, &self.request_model]);
                self.message_start(&mut out);
            }
            b"step.start" => self.step_start(&root, &mut out),
            b"step.delta" => self.step_delta(&root, &mut out),
            b"step.stop" => self.block_stop(&mut out),
            b"interaction.completed" | b"finish" => self.message_delta(&root, &mut out),
            b"response.failed" | b"interaction.failed" => self.error(&root, &mut out),
            b"done" => self.message_stop(&mut out),
            _ => {}
        }
        Ok(out)
    }
}
