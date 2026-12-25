//! OpenAI Chat Completions responses -> OpenAI Responses responses
//! (internal/translator/openai/openai/responses/openai_openai-responses_response.go).
//!
//! Tool calls are keyed by `choice:tool` index. Calls to a declared custom tool become
//! `custom_tool_call` items; `apply_patch` arguments stream through the patch input
//! decoder, and invalid or conflicting patch calls end the response with
//! `response.failed` (Go's ToolInputError contract).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::json::{self as gj, AnyValue, Res};

use crate::xlate::apply_patch::{self, CallState};
use crate::xlate::claude_responses_response::{Echo, copy_request_fields, pick_request};
use crate::xlate::common::{now_nanos, now_unix, request_model_name, sse_event, trim_space};
use crate::xlate::openai_responses::{ToolIndex, unwrap_custom_tool_input};
use crate::xlate::stream::GoStream;
use crate::xlate::{Error, Registered, ResponseCtx};

mod completion;
mod non_stream;
mod tool_items;
pub use non_stream::non_stream;

pub static PAIR: Registered = registered!(
    OpenAIResponse -> OpenAI,
    request: |ctx, body| crate::xlate::openai_responses::convert(ctx.model, body, ctx.stream),
    non_stream: non_stream,
    go_stream: go_stream,
    token_count: None,
);

static RESPONSE_IDS: AtomicU64 = AtomicU64::new(0);

/// incompleteByFinishReason.
fn incomplete_details(reason: &[u8]) -> Option<&'static [u8]> {
    match reason {
        b"length" | b"max_tokens" => Some(br#"{"reason":"max_output_tokens"}"#),
        b"content_filter" => Some(br#"{"reason":"content_filter"}"#),
        _ => None,
    }
}

fn status(reason: &[u8]) -> &'static str {
    if incomplete_details(reason).is_some() {
        "incomplete"
    } else {
        "completed"
    }
}

fn event(name: &str, payload: &[u8]) -> Vec<u8> {
    sse_event(name, payload)
}

fn with_prefix(prefix: &[u8], id: &[u8]) -> Vec<u8> {
    [prefix, id].concat()
}

#[derive(Default)]
struct State {
    original: Vec<u8>,
    translated: Vec<u8>,
    model: String,
    request: Vec<u8>,
    index: Option<ToolIndex>,
    tool_error: Option<String>,
    patch_calls: HashMap<String, CallState>,
    seq: i64,
    response_id: Vec<u8>,
    created: i64,
    started: bool,
    completed_emitted: bool,
    /// CompletionPending: the last finish_reason left every item done (0ea4e1dc).
    completion_pending: bool,
    reasoning_id: Vec<u8>,
    reasoning_index: i64,
    msg_text: HashMap<i64, Vec<u8>>,
    reasoning_buf: Vec<u8>,
    /// (id, text, output index)
    reasonings: Vec<(Vec<u8>, Vec<u8>, i64)>,
    func_args: HashMap<String, Vec<u8>>,
    func_names: HashMap<String, Vec<u8>>,
    func_call_ids: HashMap<String, Vec<u8>>,
    func_conflicts: HashSet<String>,
    func_output_ix: HashMap<String, i64>,
    func_args_sent: HashMap<String, usize>,
    msg_output_ix: HashMap<i64, i64>,
    next_output_ix: i64,
    msg_item_added: HashSet<i64>,
    msg_content_added: HashSet<i64>,
    msg_item_done: HashSet<i64>,
    func_item_added: HashSet<String>,
    func_item_custom: HashMap<String, bool>,
    func_item_done: HashSet<String>,
    finish_reason: Vec<u8>,
    prompt_tokens: i64,
    cached_tokens: i64,
    completion_tokens: i64,
    total_tokens: i64,
    reasoning_tokens: i64,
    usage_seen: bool,
}

pub fn go_stream(ctx: &ResponseCtx<'_>) -> Box<dyn GoStream> {
    let request = pick_request(ctx.original_request, ctx.translated_request).to_vec();
    Box::new(State {
        original: ctx.original_request.to_vec(),
        translated: ctx.translated_request.to_vec(),
        model: ctx.model.to_owned(),
        index: Some(ToolIndex::from_raw(&request)),
        request,
        ..Default::default()
    })
}

impl State {
    fn index(&self) -> &ToolIndex {
        self.index.as_ref().expect("tool index is built with the stream")
    }

    fn next_seq(&mut self) -> i64 {
        self.seq += 1;
        self.seq
    }

    fn alloc_output_index(&mut self) -> i64 {
        let index = self.next_output_ix;
        self.next_output_ix += 1;
        index
    }

    fn fail(&mut self, err: String, out: &mut Vec<Vec<u8>>) {
        if self.tool_error.is_none() {
            self.tool_error = Some(err);
            let seq = self.next_seq();
            out.push(event("response.failed", &apply_patch::failure(&self.response_id, seq)));
        }
    }

    fn reasoning_event(&mut self, template: &[u8], text_path: &str, text: &[u8]) -> Vec<u8> {
        let mut payload = template.to_vec();
        let seq = self.next_seq();
        gj::set_int(&mut payload, "sequence_number", seq);
        gj::set_str(&mut payload, "item_id", &self.reasoning_id);
        gj::set_int(&mut payload, "output_index", self.reasoning_index);
        if !text_path.is_empty() {
            gj::set_str(&mut payload, text_path, text);
        }
        payload
    }

    fn stop_reasoning(&mut self, out: &mut Vec<Vec<u8>>) {
        let text = std::mem::take(&mut self.reasoning_buf);
        let done = self.reasoning_event(
            br#"{"type":"response.reasoning_summary_text.done","sequence_number":0,"item_id":"","output_index":0,"summary_index":0,"text":""}"#,
            "text",
            &text,
        );
        out.push(event("response.reasoning_summary_text.done", &done));
        let part = self.reasoning_event(
            br#"{"type":"response.reasoning_summary_part.done","sequence_number":0,"item_id":"","output_index":0,"summary_index":0,"part":{"type":"summary_text","text":""}}"#,
            "part.text",
            &text,
        );
        out.push(event("response.reasoning_summary_part.done", &part));
        let mut item = br#"{"type":"response.output_item.done","item":{"id":"","type":"reasoning","encrypted_content":"","summary":[{"type":"summary_text","text":""}]},"output_index":0,"sequence_number":0}"#.to_vec();
        let seq = self.next_seq();
        gj::set_int(&mut item, "sequence_number", seq);
        gj::set_str(&mut item, "item.id", &self.reasoning_id);
        gj::set_int(&mut item, "output_index", self.reasoning_index);
        gj::set_str(&mut item, "item.summary.0.text", &text);
        out.push(event("response.output_item.done", &item));
        let id = std::mem::take(&mut self.reasoning_id);
        self.reasonings.push((id, text, self.reasoning_index));
    }

    fn message_id(&self, index: i64) -> Vec<u8> {
        format!("msg_{}_{index}", String::from_utf8_lossy(&self.response_id)).into_bytes()
    }

    fn message_done(&mut self, index: i64, out: &mut Vec<Vec<u8>>) {
        if !self.msg_item_added.contains(&index) || self.msg_item_done.contains(&index) {
            return;
        }
        let output_index = self.msg_output_ix.get(&index).copied().unwrap_or(0);
        let text = self.msg_text.get(&index).cloned().unwrap_or_default();
        let id = self.message_id(index);
        for (name, template, path) in [
            (
                "response.output_text.done",
                &br#"{"type":"response.output_text.done","sequence_number":0,"item_id":"","output_index":0,"content_index":0,"text":"","logprobs":[]}"#[..],
                "text",
            ),
            (
                "response.content_part.done",
                br#"{"type":"response.content_part.done","sequence_number":0,"item_id":"","output_index":0,"content_index":0,"part":{"type":"output_text","annotations":[],"logprobs":[],"text":""}}"#,
                "part.text",
            ),
        ] {
            let mut payload = template.to_vec();
            let seq = self.next_seq();
            gj::set_int(&mut payload, "sequence_number", seq);
            gj::set_str(&mut payload, "item_id", &id);
            gj::set_int(&mut payload, "output_index", output_index);
            gj::set_int(&mut payload, "content_index", 0);
            gj::set_str(&mut payload, path, &text);
            out.push(event(name, &payload));
        }
        let mut item = br#"{"type":"response.output_item.done","sequence_number":0,"output_index":0,"item":{"id":"","type":"message","status":"completed","content":[{"type":"output_text","annotations":[],"logprobs":[],"text":""}],"role":"assistant"}}"#.to_vec();
        let seq = self.next_seq();
        gj::set_int(&mut item, "sequence_number", seq);
        gj::set_int(&mut item, "output_index", output_index);
        gj::set_str(&mut item, "item.id", &id);
        gj::set_str(&mut item, "item.status", status(&self.finish_reason));
        gj::set_str(&mut item, "item.content.0.text", &text);
        out.push(event("response.output_item.done", &item));
        self.msg_item_done.insert(index);
    }

    fn start(&mut self, root: &Res<'_>, out: &mut Vec<Vec<u8>>) {
        self.response_id = root.get("id").bytes().into_owned();
        self.created = root.get("created").int();
        let mut model = request_model_name(&self.original, &self.translated);
        if model.is_empty() {
            model = self.model.as_bytes().to_vec();
        }
        for (name, template) in [
            (
                "response.created",
                &br#"{"type":"response.created","sequence_number":0,"response":{"id":"","object":"response","created_at":0,"status":"in_progress","background":false,"error":null,"output":[]}}"#[..],
            ),
            (
                "response.in_progress",
                br#"{"type":"response.in_progress","sequence_number":0,"response":{"id":"","object":"response","created_at":0,"status":"in_progress","output":[]}}"#,
            ),
        ] {
            let mut payload = template.to_vec();
            let seq = self.next_seq();
            gj::set_int(&mut payload, "sequence_number", seq);
            gj::set_str(&mut payload, "response.id", &self.response_id);
            gj::set_int(&mut payload, "response.created_at", self.created);
            if !model.is_empty() {
                gj::set_str(&mut payload, "response.model", &model);
            }
            out.push(event(name, &payload));
        }
        self.started = true;
    }

    /// One choice of a chunk; false stops the chunk.
    fn choice(&mut self, choice: &Res<'_>, out: &mut Vec<Vec<u8>>) -> bool {
        let index = choice.get("index").int();
        let delta = choice.get("delta");
        if delta.exists() {
            let mut rc = delta.get("reasoning_content");
            if !rc.exists() || rc.bytes().is_empty() {
                rc = delta.get("reasoning");
            }
            let reasoning = rc.bytes().into_owned();
            if rc.exists() && !reasoning.is_empty() {
                if self.reasoning_id.is_empty() {
                    self.reasoning_id =
                        format!("rs_{}_{index}", String::from_utf8_lossy(&self.response_id)).into_bytes();
                    self.reasoning_index = self.alloc_output_index();
                    let mut item = br#"{"type":"response.output_item.added","sequence_number":0,"output_index":0,"item":{"id":"","type":"reasoning","status":"in_progress","summary":[]}}"#.to_vec();
                    let seq = self.next_seq();
                    gj::set_int(&mut item, "sequence_number", seq);
                    gj::set_int(&mut item, "output_index", self.reasoning_index);
                    gj::set_str(&mut item, "item.id", &self.reasoning_id);
                    out.push(event("response.output_item.added", &item));
                    let part = self.reasoning_event(
                        br#"{"type":"response.reasoning_summary_part.added","sequence_number":0,"item_id":"","output_index":0,"summary_index":0,"part":{"type":"summary_text","text":""}}"#,
                        "",
                        b"",
                    );
                    out.push(event("response.reasoning_summary_part.added", &part));
                }
                self.reasoning_buf.extend_from_slice(&reasoning);
                let msg = self.reasoning_event(
                    br#"{"type":"response.reasoning_summary_text.delta","sequence_number":0,"item_id":"","output_index":0,"summary_index":0,"delta":""}"#,
                    "delta",
                    &reasoning,
                );
                out.push(event("response.reasoning_summary_text.delta", &msg));
            }

            let content = delta.get("content");
            let text = content.bytes().into_owned();
            if content.exists() && !text.is_empty() {
                if !self.reasoning_id.is_empty() {
                    self.stop_reasoning(out);
                }
                if !self.msg_output_ix.contains_key(&index) {
                    let output_index = self.alloc_output_index();
                    self.msg_output_ix.insert(index, output_index);
                }
                let output_index = self.msg_output_ix[&index];
                let id = self.message_id(index);
                if self.msg_item_added.insert(index) {
                    let mut item = br#"{"type":"response.output_item.added","sequence_number":0,"output_index":0,"item":{"id":"","type":"message","status":"in_progress","content":[],"role":"assistant"}}"#.to_vec();
                    let seq = self.next_seq();
                    gj::set_int(&mut item, "sequence_number", seq);
                    gj::set_int(&mut item, "output_index", output_index);
                    gj::set_str(&mut item, "item.id", &id);
                    out.push(event("response.output_item.added", &item));
                }
                if self.msg_content_added.insert(index) {
                    let mut part = br#"{"type":"response.content_part.added","sequence_number":0,"item_id":"","output_index":0,"content_index":0,"part":{"type":"output_text","annotations":[],"logprobs":[],"text":""}}"#.to_vec();
                    let seq = self.next_seq();
                    gj::set_int(&mut part, "sequence_number", seq);
                    gj::set_str(&mut part, "item_id", &id);
                    gj::set_int(&mut part, "output_index", output_index);
                    gj::set_int(&mut part, "content_index", 0);
                    out.push(event("response.content_part.added", &part));
                }
                let mut msg = br#"{"type":"response.output_text.delta","sequence_number":0,"item_id":"","output_index":0,"content_index":0,"delta":"","logprobs":[]}"#.to_vec();
                let seq = self.next_seq();
                gj::set_int(&mut msg, "sequence_number", seq);
                gj::set_str(&mut msg, "item_id", &id);
                gj::set_int(&mut msg, "output_index", output_index);
                gj::set_int(&mut msg, "content_index", 0);
                gj::set_str(&mut msg, "delta", &text);
                out.push(event("response.output_text.delta", &msg));
                self.msg_text.entry(index).or_default().extend_from_slice(&text);
            }

            let calls = delta.get("tool_calls");
            if calls.is_array() && !calls.array().is_empty() {
                if !self.reasoning_id.is_empty() {
                    self.stop_reasoning(out);
                }
                self.message_done(index, out);
                for call in calls.array() {
                    if !self.tool_call(index, &call, out) {
                        break;
                    }
                }
            }
        }
        if self.tool_error.is_some() {
            return false;
        }
        let finish = choice.get("finish_reason").bytes().into_owned();
        if !finish.is_empty() {
            self.finish_reason = finish;
            self.finalize_open_items(out);
            self.completion_pending = self.can_finalize_response();
        }
        self.tool_error.is_none()
    }
}

impl GoStream for State {
    fn line(&mut self, line: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
        if self.tool_error.is_some() || self.completed_emitted {
            return Ok(vec![]);
        }
        let mut raw = line;
        if let Some(rest) = raw.strip_prefix(b"data:") {
            raw = trim_space(rest);
        }
        let raw = trim_space(raw);
        if raw.is_empty() {
            return Ok(vec![]);
        }
        let done = raw == b"[DONE]";
        if done && (!self.started || self.completed_emitted) {
            return Ok(vec![]);
        }
        let root = gj::parse(raw);
        if !done {
            let object = root.get("object").bytes();
            if !object.is_empty() && object.as_ref() != b"chat.completion.chunk" {
                return Ok(vec![]);
            }
            if !root.get("choices").is_array() {
                return Ok(vec![]);
            }
        }
        let usage = root.get("usage");
        if usage.exists() {
            self.usage(&usage);
        }
        let mut out = vec![];
        if !self.started {
            self.start(&root, &mut out);
        }
        if done {
            self.finalize_open_items(&mut out);
            if self.tool_error.is_some() {
                return Ok(out);
            }
            if self.func_item_added.iter().any(|k| !self.func_item_done.contains(k)) {
                return Ok(out);
            }
            if self.msg_item_added.is_empty() && self.func_item_added.is_empty() {
                return Ok(out);
            }
            self.completed_emitted = true;
            let completed = self.completed_event();
            out.push(completed);
            return Ok(out);
        }
        for choice in root.get("choices").array() {
            if !self.choice(&choice, &mut out) {
                break;
            }
        }
        Ok(out)
    }

    fn tool_input_failed(&self) -> bool {
        self.tool_error.is_some()
    }

    fn can_finalize_response_stream(&self) -> bool {
        self.tool_error.is_none() && !self.completed_emitted && self.completion_pending
    }

    /// FinalizeToolInput: a patch-enabled stream that ends without its terminator fails,
    /// unless EOF can complete it.
    fn finalize_tool_input(&mut self) -> Vec<Vec<u8>> {
        if self.tool_error.is_some()
            || self.completed_emitted
            || self.can_finalize_response_stream()
            || !self.index().has_apply_patch()
        {
            return vec![];
        }
        self.tool_error = Some("upstream apply_patch stream ended before protocol completion".into());
        self.seq += 1;
        vec![event(
            "response.failed",
            &apply_patch::failure(&self.response_id, self.seq),
        )]
    }
}
