//! Gemini Interactions responses -> OpenAI Responses responses (with the apply_patch
//! custom-tool bridge), and OpenAI Responses responses -> Interactions responses
//! (internal/translator/openai/interactions/responses/interactions_openai_responses_response.go).

use std::collections::{HashMap, HashSet};

use crate::json::{self as gj, Kind, Res};

use crate::xlate::apply_patch::{self, CallState};
use crate::xlate::common::{format_rfc3339_utc, now_nanos, now_unix, request_model_name, sse_event, trim_space};
use crate::xlate::gemini_interactions::first_existing;
use crate::xlate::openai_interactions::{
    antigravity_name_to_client, antigravity_name_to_upstream, first_nonblank, is_antigravity, json_string_value,
};
use crate::xlate::responses_interactions::{
    content_part, content_part_to_responses, content_texts, function_call_item, function_call_step, summary_parts,
    tool_identity_map,
};
use crate::xlate::responses_tools::{Identity, unwrap_custom_tool_input};
use crate::xlate::stream::GoStream;
use crate::xlate::{Error, ResponseCtx};

mod calls;
mod non_stream;
mod step_events;
mod step_stop;
mod terminal;
#[cfg(test)]
mod tests;
mod to_interactions;
use calls::call_arguments;
pub(crate) use non_stream::interactions_to_responses_non_stream;
use non_stream::{identity_source, incomplete_reason};
pub(crate) use to_interactions::{responses_to_interactions_non_stream, responses_to_interactions_stream};

fn string(res: &Res<'_>) -> Vec<u8> {
    res.bytes().into_owned()
}

/// interactionsSSEPayload: the payload of one line or frame.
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

/// responseModel.
fn response_model(model: &str, root: &Res<'_>) -> Vec<u8> {
    first_nonblank(&[
        model.as_bytes(),
        &root.get("model").bytes(),
        &root.get("response.model").bytes(),
        &root.get("interaction.model").bytes(),
    ])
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

/// interactionsReasoningEncryptedContent: a trimmed signature Go recognizes, else empty.
fn encrypted_content(raw: &[u8]) -> Vec<u8> {
    let candidate = trim_space(raw);
    if !candidate.is_empty() && crate::signature::is_recognized_reasoning_signature(candidate) {
        candidate.to_vec()
    } else {
        vec![]
    }
}

/// interactionsThoughtSignature.
fn thought_signature(step: &Res<'_>) -> Vec<u8> {
    for path in [
        "encrypted_content",
        "signature",
        "thought_signature",
        "thoughtSignature",
        "extra_content.google.thought_signature",
    ] {
        let signature = encrypted_content(&step.get(path).bytes());
        if !signature.is_empty() {
            return signature;
        }
    }
    let mut signature = vec![];
    let content = step.get("content");
    if content.is_array() {
        content.each(|_, part| {
            let candidate = first_nonblank(&[
                &part.get("signature").bytes(),
                &part.get("thought_signature").bytes(),
                &part.get("thoughtSignature").bytes(),
                &part.get("extra_content.google.thought_signature").bytes(),
            ]);
            signature = encrypted_content(&candidate);
            signature.is_empty()
        });
    }
    signature
}

/// setResponsesUsageFromInteractions: token counts always present (zero when missing).
fn set_responses_usage(out: &mut Vec<u8>, path: &str, usage: &Res<'_>) {
    let value = |paths: &[&str]| {
        let v = first_existing(usage, paths);
        v.exists().then(|| v.int())
    };
    let (mut input, mut output, mut total) = (0, 0, 0);
    if usage.exists() {
        input = value(&["input_tokens", "total_input_tokens"]).unwrap_or(0);
        output = value(&["output_tokens", "total_output_tokens"]).unwrap_or(0);
        total = value(&["total_tokens"]).unwrap_or(input.wrapping_add(output));
    }
    gj::set_int(out, &format!("{path}.input_tokens"), input);
    gj::set_int(out, &format!("{path}.output_tokens"), output);
    gj::set_int(out, &format!("{path}.total_tokens"), total);
    if usage.exists() {
        if let Some(cached) = value(&["cached_tokens", "total_cached_tokens"]) {
            gj::set_int(out, &format!("{path}.input_tokens_details.cached_tokens"), cached);
        }
        if let Some(reasoning) = value(&["reasoning_tokens", "total_thought_tokens"]) {
            gj::set_int(
                out,
                &format!("{path}.output_tokens_details.reasoning_tokens"),
                reasoning,
            );
        }
    }
}

// ---------------------------------------------------------------------------------------
// Interactions -> Responses (stream)

/// interactionsFunctionCallState. Errors only matter by presence: every apply_patch
/// failure ends the stream with the same `response.failed` event.
#[derive(Default)]
struct Call {
    id: Vec<u8>,
    call_id: Vec<u8>,
    item_id_seen: bool,
    call_id_seen: bool,
    initial_arguments: Vec<u8>,
    raw_name: Vec<u8>,
    added: bool,
    patch: Option<CallState>,
    pending_error: bool,
    snapshot_arguments: Vec<u8>,
    snapshot_input: String,
    has_snapshot: bool,
    name: Vec<u8>,
    namespace: Vec<u8>,
    custom: bool,
    arguments: Vec<u8>,
    fragments: Vec<Vec<u8>>,
    source_stopped: bool,
    stop_pending: bool,
    identity_finalized: bool,
    arguments_done: bool,
    item_done: bool,
}

/// interactionsToResponsesStreamState.
#[derive(Default)]
struct ToResponses {
    model: String,
    original: Vec<u8>,
    translated: Vec<u8>,
    tool_input_failed: bool,
    id: Vec<u8>,
    /// `ItemIDPrefix` (Go b0db5448): a random UUID per response, so the fallback item IDs
    /// of different responses never collide.
    item_prefix: String,
    environment: Vec<u8>,
    calls: HashMap<i64, Call>,
    item_ids: HashMap<i64, Vec<u8>>,
    item_types: HashMap<i64, Vec<u8>>,
    encrypted: HashMap<i64, Vec<u8>>,
    summaries: HashMap<i64, Vec<Vec<u8>>>,
    texts: HashMap<i64, Vec<u8>>,
    seq: i64,
    done: bool,
    terminal: bool,
    source_failed: bool,
    identities: HashMap<Vec<u8>, Identity>,
    pending_envelope_error: bool,
    pending_identity_errors: HashSet<i64>,
    item_identity_indexes: HashMap<Vec<u8>, i64>,
    call_identity_indexes: HashMap<Vec<u8>, i64>,
    antigravity: bool,
}

pub(crate) fn interactions_to_responses_stream(ctx: &ResponseCtx<'_>) -> Box<dyn GoStream> {
    let antigravity = is_antigravity(ctx.model.as_bytes());
    let source = identity_source(ctx);
    Box::new(ToResponses {
        model: ctx.model.to_owned(),
        original: ctx.original_request.to_vec(),
        translated: ctx.translated_request.to_vec(),
        identities: if source.is_empty() {
            HashMap::new()
        } else {
            tool_identity_map(source, antigravity)
        },
        antigravity,
        item_prefix: uuid::Uuid::new_v4().to_string(),
        ..ToResponses::default()
    })
}

/// interactionsFallbackItemID.
fn fallback_item_id(prefix: &str, index: i64) -> Vec<u8> {
    format!("item_{prefix}_{index}").into_bytes()
}

fn index_root(index: i64) -> Res<'static> {
    gj::parse(format!(r#"{{"index":{index}}}"#).as_bytes()).into_owned()
}

impl ToResponses {
    fn next_seq(&mut self) -> i64 {
        self.seq += 1;
        self.seq
    }

    fn is_patch(&self, name: &[u8]) -> bool {
        self.identities.get(name).is_some_and(|i| i.apply_patch)
    }

    /// interactionsHasPatchBridge.
    fn has_patch_bridge(&self) -> bool {
        self.identities.values().any(|i| i.apply_patch)
    }

    fn item_type(&self, index: i64) -> &[u8] {
        self.item_types.get(&index).map_or(&[][..], |t| t)
    }

    fn item_id(&self, index: i64) -> Vec<u8> {
        self.item_ids.get(&index).cloned().unwrap_or_default()
    }

    /// interactionsPatchFailure.
    fn failure(&mut self) -> Vec<Vec<u8>> {
        if self.terminal {
            return vec![];
        }
        self.tool_input_failed = true;
        self.terminal = true;
        let seq = self.next_seq();
        vec![sse_event("response.failed", &apply_patch::failure(&self.id, seq))]
    }

    /// interactionsPatchDelta.
    fn patch_delta(&mut self, index: i64, delta: &str) -> Vec<Vec<u8>> {
        if delta.is_empty() {
            return vec![];
        }
        let seq = self.next_seq();
        let payload = self.calls[&index]
            .patch
            .as_ref()
            .expect("patch call")
            .input_delta(delta, seq);
        vec![sse_event("response.custom_tool_call_input.delta", &payload)]
    }
}

impl GoStream for ToResponses {
    /// ConvertInteractionsResponseToOpenAIResponses.
    fn line(&mut self, line: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
        if self.done || self.tool_input_failed || self.source_failed {
            return Ok(vec![]);
        }
        let payload = sse_payload(line);
        if payload.is_empty() {
            return Ok(vec![]);
        }
        let valid = gj::valid(&payload);
        if payload == b"[DONE]" || (valid && gj::get(&payload, "event_type").bytes().as_ref() == b"done") {
            let mut events = self.finish_patch_calls();
            if self.tool_input_failed {
                return Ok(events);
            }
            self.done = true;
            self.terminal = true;
            events.push(b"data: [DONE]".to_vec());
            return Ok(events);
        }
        if self.terminal {
            return Ok(vec![]);
        }
        let root = gj::parse(&payload);
        if !root.exists() {
            return Ok(vec![]);
        }
        let event_type = string(&root.get("event_type"));
        if !valid {
            let step = root.get("step");
            let Ok(index) = self.resolve_index(&root.get("index"), &step, 0) else {
                return Ok(self.failure());
            };
            if event_type.starts_with(b"step.") {
                let step_name_patch = self.is_patch(&step.get("name").bytes());
                let call = self.calls.entry(index).or_insert_with(|| {
                    let id = string(&step.get("id"));
                    let call_id = string(&step.get("call_id"));
                    Call {
                        item_id_seen: !id.is_empty(),
                        call_id_seen: !call_id.is_empty(),
                        id,
                        call_id,
                        ..Call::default()
                    }
                });
                call.pending_error = true;
                let raw_name_patch = self.identities.get(&call.raw_name).is_some_and(|i| i.apply_patch);
                if raw_name_patch || step_name_patch {
                    return Ok(self.failure());
                }
            } else {
                self.pending_envelope_error = true;
                if self.calls.values().any(|c| c.patch.is_some()) {
                    return Ok(self.failure());
                }
            }
        }
        Ok(match event_type.as_slice() {
            b"interaction.created" => vec![self.created(&root)],
            b"step.start" => self.step_start(&root),
            b"step.delta" => self.step_delta(&root),
            b"step.stop" => self.step_stop(&root),
            b"interaction.completed" | b"finish" => self.interaction_completed(&root),
            b"response.failed" | b"interaction.failed" => {
                if self.has_patch_bridge() {
                    self.failure()
                } else {
                    self.source_failed = true;
                    self.terminal = true;
                    vec![self.failed(&root)]
                }
            }
            _ => vec![],
        })
    }

    fn tool_input_failed(&self) -> bool {
        self.tool_input_failed
    }

    /// FinalizeToolInput: a stream with the apply_patch bridge that ends without its
    /// terminator fails.
    fn finalize_tool_input(&mut self) -> Vec<Vec<u8>> {
        if self.tool_input_failed || self.terminal || !self.has_patch_bridge() {
            return vec![];
        }
        self.tool_input_failed = true;
        self.terminal = true;
        let seq = self.next_seq();
        vec![sse_event("response.failed", &apply_patch::failure(&self.id, seq))]
    }
}
