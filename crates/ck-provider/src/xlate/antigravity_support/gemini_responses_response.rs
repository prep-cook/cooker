//! The items of `gemini_responses_response` the Antigravity pairs reach (owner ruling 68-70: Antigravity keeps
//! its pair conversions as adapter internals).

use crate::gostr::GoStr;
use crate::json::{self as gj, Res};
use crate::signature::{Provider, provider_from_model_name};
use crate::xlate::antigravity_support::claude_responses_response::{Echo, copy_request_fields, pick_request};
use crate::xlate::antigravity_support::gemini_responses::{
    ANY, BYPASS_SIGNATURE, FUNCTION, NEXT, PREVIOUS, STANDALONE, TEXT, cache_text_signatures, encode_carrier,
};
use crate::xlate::apply_patch::{self, CallState};
use crate::xlate::common::{
    go_runes, now_nanos, now_unix, parse_rfc3339_unix, request_model_name, restore_sanitized_tool_name,
    sanitized_tool_name_map, sse_event, trim_space,
};
use crate::xlate::gemini_web_search::{self as ws, PartMapping};
use crate::xlate::responses_tools::{Identity, reverse_identity_map, unwrap_custom_tool_input};
use crate::xlate::stream::GoStream;
use crate::xlate::{Error, ResponseCtx};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};

mod emit;
mod evidence;
mod items;
mod non_stream;
mod parts;

use evidence::*;
use items::*;
pub use non_stream::non_stream;
pub(crate) use non_stream::report_usage;

static RESPONSE_IDS: AtomicU64 = AtomicU64::new(0);

static FUNCTION_CALL_IDS: AtomicU64 = AtomicU64::new(0);

/// unwrapRequestRoot: a `request` wrapper holding the Responses request.
fn unwrap_request_root(root: Res<'_>) -> Res<'_> {
    let req = root.get("request");
    if req.exists() && (req.get("model").exists() || req.get("input").exists() || req.get("instructions").exists()) {
        req
    } else {
        root
    }
}

/// unwrapGeminiResponseRoot: Vertex-style `response` wrappers.
fn unwrap_response_root(root: Res<'_>) -> Res<'_> {
    let resp = root.get("response");
    if resp.exists()
        && (resp.get("candidates").exists()
            || resp.get("responseId").exists()
            || resp.get("usageMetadata").exists()
            || resp.get("cpaUsageMetadata").exists())
    {
        resp
    } else {
        root
    }
}

fn has_effective_google_search(raw: &[u8]) -> bool {
    if raw.is_empty() {
        return false;
    }
    if gj::get(raw, "requestType").bytes().as_ref() == b"web_search" {
        return true;
    }
    ["request.tools", "tools"].iter().any(|path| {
        let tools = gj::get(raw, *path);
        tools.is_array() && tools.array().iter().any(|t| t.get("googleSearch").exists())
    })
}

fn is_upstream_gemini_request(raw: &[u8]) -> bool {
    !raw.is_empty()
        && (gj::get(raw, "requestType").exists()
            || gj::get(raw, "contents").exists()
            || gj::get(raw, "request.contents").exists())
}

/// determineWebSearchStreamMode: whether visible text waits for the web search item.
fn web_search_stream_mode(model: &str, request_model: &[u8], original: &[u8], request: &[u8]) -> bool {
    if !original.is_empty() && !ws::allows_web_search_tool_choice(&unwrap_request_root(gj::parse(original))) {
        return false;
    }
    if !request.is_empty() {
        let root = unwrap_request_root(gj::parse(request));
        if root.get("tool_choice").exists() && !ws::allows_web_search_tool_choice(&root) {
            return false;
        }
        if is_upstream_gemini_request(request) || has_effective_google_search(request) {
            return has_effective_google_search(request);
        }
    }
    let picked = pick_request(original, request);
    if picked.is_empty() {
        return false;
    }
    let root = unwrap_request_root(gj::parse(picked));
    ws::has_web_search_tool(&root)
        && ws::allows_web_search_tool_choice(&root)
        && (ws::model_supports_web_search(model)
            || ws::model_supports_web_search(&String::from_utf8_lossy(request_model)))
}

/// common.SetResponsesToolCallIdentity.
fn set_identity(item: &mut Vec<u8>, name: &[u8], namespace: &[u8], path: &str) {
    let at = |key: &str| {
        if path.is_empty() {
            key.to_owned()
        } else {
            format!("{path}.{key}")
        }
    };
    gj::set_str(item, &at("name"), name);
    if namespace.is_empty() {
        gj::delete(item, &at("namespace"));
    } else {
        gj::set_str(item, &at("namespace"), namespace);
    }
}

fn event(name: &str, payload: &[u8]) -> Vec<u8> {
    sse_event(name, payload)
}

fn rune_count(text: &[u8]) -> i64 {
    go_runes(text).count() as i64
}

struct CompletedReasoning {
    id: Vec<u8>,
    signature: Vec<u8>,
    text: Vec<u8>,
}

#[derive(Default)]
struct State {
    model: String,
    original: Vec<u8>,
    translated: Vec<u8>,
    request: Vec<u8>,
    tool_error: Option<String>,
    seq: i64,
    response_id: Vec<u8>,
    created_at: i64,
    started: bool,
    completed: bool,
    /// The first source finish, kept across a usage-only tail or `[DONE]`.
    finish_reason: Vec<u8>,
    usage: Usage,
    /// Go's per-call `messageStatus`: the terminal status while finishing.
    message_status: &'static str,

    msg_opened: bool,
    msg_closed: bool,
    msg_index: i64,
    current_msg_id: Vec<u8>,
    item_text: Vec<u8>,

    reasoning_opened: bool,
    reasoning_index: i64,
    reasoning_item_id: Vec<u8>,
    reasoning_enc: Vec<u8>,
    reasoning_direction: &'static str,
    reasoning_target: &'static str,
    reasoning_buf: Vec<u8>,
    reasoning_pending_deltas: Vec<Vec<u8>>,
    reasoning_closed: bool,
    pending_reasoning_signature: Vec<u8>,
    detached_reasoning: HashMap<i64, (Vec<u8>, Vec<u8>)>,
    completed_messages: HashMap<i64, CompletedMessage>,
    completed_reasoning: HashMap<i64, CompletedReasoning>,
    seen_reasoning_signatures: HashSet<Vec<u8>>,
    last_semantic_kind: &'static str,
    hidden_text_signatures: HashMap<Vec<u8>, Vec<Vec<u8>>>,

    next_index: i64,
    func_args: BTreeMap<i64, Vec<u8>>,
    func_input: HashMap<i64, Vec<u8>>,
    func_custom: HashMap<i64, bool>,
    func_tool_search: HashSet<i64>,
    /// This chunk's `candidates.0.finishReason`.
    chunk_finish_reason: Vec<u8>,
    func_names: HashMap<i64, Vec<u8>>,
    func_namespaces: HashMap<i64, Vec<u8>>,
    func_call_ids: HashMap<i64, Vec<u8>>,
    func_done: HashSet<i64>,
    sanitized_names: Option<HashMap<Vec<u8>, Vec<u8>>>,
    identities: HashMap<Vec<u8>, Identity>,
    evidence: EvidenceLog,

    web_search_stream_mode: bool,
    ws_opened: bool,
    ws_done: bool,
    ws_index: i64,
    ws_item_id: Vec<u8>,
    ws_query: Vec<u8>,
    ws_queries: Vec<Vec<u8>>,
    ws_sources: Vec<Vec<u8>>,
    ws_buffered_deltas: Vec<Vec<u8>>,
    ws_buffered_parts: Vec<(i64, Vec<u8>)>,
    grounding: Option<Vec<u8>>,
    part_mappings: Vec<PartMapping>,
    current_logical_part_index: i64,
    current_part_kind: &'static str,
    has_seen_first_part: bool,
    text_part_run_active: bool,
    current_msg_rune_offset: i64,
    emitted_annotation_count: HashMap<i64, usize>,
}

impl EvidenceLog {
    /// geminiRecordFunctionEvidence: full snapshots are evidence, never source prefixes.
    fn record(&mut self, identities: &HashMap<Vec<u8>, Identity>, fc: &Res<'_>, part_index: i64, valid: bool) -> usize {
        let name = fc.get("name").bytes().into_owned();
        let id = fc.get("id").bytes().into_owned();
        let mut keys: Vec<Vec<u8>> = vec![];
        if part_index >= 0 {
            keys.push(format!("part:{part_index}").into_bytes());
        }
        if !id.is_empty() {
            keys.push([&b"id:"[..], &id].concat());
        }
        if keys.is_empty() && name.is_empty() {
            keys.push(format!("unknown:{}", self.keys.len()).into_bytes());
        }
        let is_patch = |n: &[u8]| identities.get(n).is_some_and(|i| i.apply_patch);
        let mut patch_related = is_patch(&name);
        let mut found: Option<usize> = None;
        let mut conflict = false;
        for key in &keys {
            if let Some(&prior) = self.keys.get(key) {
                patch_related |= self.items[prior].apply_patch;
                match found {
                    None => found = Some(prior),
                    Some(current) if current != prior => conflict = true,
                    _ => {}
                }
            }
        }
        const CONFLICT: &str = "conflicting apply_patch call indexes";
        if conflict {
            if patch_related {
                // Reject before rebinding either call's aliases or provenance.
                self.items.push(Evidence {
                    apply_patch: true,
                    err: Some(CONFLICT.into()),
                    ..Default::default()
                });
                return self.items.len() - 1;
            }
            if let Some(found) = found {
                self.items[found].err = Some(CONFLICT.into());
            }
        }
        let index = found.unwrap_or_else(|| {
            self.items.push(Evidence::default());
            self.items.len() - 1
        });
        let evidence = &mut self.items[index];
        if part_index >= 0 {
            if evidence.has_part_index && evidence.part_index != part_index {
                evidence.record_error("conflicting apply_patch part index");
            } else {
                evidence.part_index = part_index;
                evidence.has_part_index = true;
            }
        }
        if is_patch(&name) {
            evidence.apply_patch = true;
        }
        if !name.is_empty() {
            if !evidence.raw_name.is_empty() && evidence.raw_name != name {
                evidence.record_error("conflicting apply_patch call name");
            } else {
                evidence.raw_name = name;
            }
        }
        if !id.is_empty() {
            if !evidence.upstream_id.is_empty() && evidence.upstream_id != id {
                evidence.record_error("conflicting apply_patch call ID");
            } else {
                evidence.upstream_id = id;
            }
        }
        let snapshot = CallState::default().finish_arguments(&fc.get("args").raw);
        if !valid {
            evidence.record_error("invalid Gemini apply_patch response JSON");
        }
        match snapshot {
            Err(err) => evidence.record_error(err),
            Ok((_, input)) => {
                if evidence.has_input && evidence.input != input {
                    evidence.record_error("conflicting apply_patch complete snapshots");
                }
                evidence.has_input = true;
                evidence.input = input;
            }
        }
        for key in keys {
            self.keys.insert(key, index);
        }
        index
    }
}

pub fn go_stream(ctx: &ResponseCtx<'_>) -> Box<dyn GoStream> {
    let request = pick_request(ctx.original_request, ctx.translated_request).to_vec();
    Box::new(State {
        model: ctx.model.to_owned(),
        original: ctx.original_request.to_vec(),
        translated: ctx.translated_request.to_vec(),
        sanitized_names: sanitized_tool_name_map(ctx.original_request),
        identities: reverse_identity_map(&request),
        request,
        last_semantic_kind: "",
        current_part_kind: "",
        reasoning_direction: "",
        reasoning_target: "",
        ..Default::default()
    })
}

/// The `encrypted_content` carrying an upstream thought signature. A Claude model's signature
/// reaches the client as the upstream sent it (Settled 68), so the client can return it
/// unchanged; CLIProxyAPI's carrier would make the next turn drop it. Other models keep the
/// carrier.
fn encrypted_content(model: &str, signature: &[u8], direction: &str, target: &str) -> Vec<u8> {
    if provider_from_model_name(model) == Provider::Claude {
        return upstream_signature(model, signature);
    }
    encode_carrier(signature, direction, target)
}

/// An upstream thought signature, or empty when it is blank. A Claude model's keeps the bytes
/// the upstream sent (Settled 68); CLIProxyAPI trims every signature.
fn upstream_signature(model: &str, raw: &[u8]) -> Vec<u8> {
    let trimmed = trim_space(raw);
    if trimmed.is_empty() || provider_from_model_name(model) != Provider::Claude {
        return trimmed.to_vec();
    }
    raw.to_vec()
}

fn grounding_exists(grounding: &Option<Vec<u8>>) -> bool {
    grounding.as_deref().is_some_and(|g| gj::parse(g).exists())
}

impl State {
    /// The terminal response, once the source finished and usage arrived or the stream
    /// ended (Go 5ec31442 defers it across a usage-only tail).
    fn finish(&mut self, done: bool, has_usage: bool, out: &mut Vec<Vec<u8>>) {
        if let Some(err) = self.evidence.pending_identity_error(&self.identities) {
            self.failed(err, out);
            return;
        }
        if !done && !has_usage {
            return;
        }
        let (event_type, status, incomplete_details) = terminal_state(&self.finish_reason);
        self.message_status = status;
        if !self.pending_reasoning_signature.is_empty() {
            let pending = std::mem::take(&mut self.pending_reasoning_signature);
            self.emit_trailing_detached_reasoning(&pending, out);
        }
        // Web search first (with all sources), then reasoning, then the message.
        self.finalize_web_search(out);
        self.finalize_reasoning(out);
        self.finalize_message(out);

        let open: Vec<i64> = self
            .func_args
            .keys()
            .copied()
            .filter(|i| !self.func_done.contains(i))
            .collect();
        for index in open {
            let call_id = self.func_call_ids.get(&index).cloned().unwrap_or_default();
            let name = self.func_names.get(&index).cloned().unwrap_or_default();
            let namespace = self.func_namespaces.get(&index).cloned().unwrap_or_default();
            if self.func_tool_search.contains(&index) {
                let args = self
                    .func_args
                    .get(&index)
                    .filter(|a| !a.is_empty())
                    .cloned()
                    .unwrap_or(b"{}".to_vec());
                let item = tool_search_call_item(&call_id, status, &args);
                let seq = self.next_seq();
                out.push(tool_search_call_event("response.output_item.done", seq, index, &item));
            } else if self.func_custom.get(&index).copied().unwrap_or(false) {
                let input = self.func_input.get(&index).cloned().unwrap_or_default();
                let item_id = [&b"ctc_"[..], &call_id].concat();
                let mut input_done = br#"{"type":"response.custom_tool_call_input.done","sequence_number":0,"item_id":"","output_index":0,"input":""}"#.to_vec();
                let seq = self.next_seq();
                gj::set_int(&mut input_done, "sequence_number", seq);
                gj::set_str(&mut input_done, "item_id", &item_id);
                gj::set_int(&mut input_done, "output_index", index);
                gj::set_str(&mut input_done, "input", &input);
                out.push(event("response.custom_tool_call_input.done", &input_done));
                let mut item_done = br#"{"type":"response.output_item.done","sequence_number":0,"output_index":0,"item":{"id":"","type":"custom_tool_call","status":"completed","input":"","call_id":"","name":""}}"#.to_vec();
                let seq = self.next_seq();
                gj::set_int(&mut item_done, "sequence_number", seq);
                gj::set_int(&mut item_done, "output_index", index);
                gj::set_str(&mut item_done, "item.id", &item_id);
                gj::set_str(&mut item_done, "item.input", &input);
                gj::set_str(&mut item_done, "item.call_id", &call_id);
                set_identity(&mut item_done, &name, &namespace, "item");
                out.push(event("response.output_item.done", &item_done));
            } else {
                let args = self
                    .func_args
                    .get(&index)
                    .filter(|a| !a.is_empty())
                    .cloned()
                    .unwrap_or(b"{}".to_vec());
                self.function_call_done(index, &call_id, &args, &name, &namespace, out);
            }
            self.func_done.insert(index);
        }

        let mut completed = br#"{"type":"response.completed","sequence_number":0,"response":{"id":"","object":"response","created_at":0,"status":"completed","background":false,"error":null}}"#.to_vec();
        gj::set_str(&mut completed, "type", event_type);
        gj::set_str(&mut completed, "response.status", status);
        if let Some(details) = incomplete_details {
            gj::set_raw(&mut completed, "response.incomplete_details", details);
        }
        let seq = self.next_seq();
        gj::set_int(&mut completed, "sequence_number", seq);
        gj::set_str(&mut completed, "response.id", &self.response_id);
        gj::set_int(&mut completed, "response.created_at", self.created_at);
        if !self.request.is_empty() {
            let root = unwrap_request_root(gj::parse(&self.request));
            copy_request_fields(&mut completed, &root.raw, "response.", Echo::default());
        }
        self.emit_late_citations(out);

        let mut outputs: Vec<Vec<u8>> = vec![];
        for index in 0..self.next_index {
            if self.ws_done && index == self.ws_index {
                outputs.push(ws::web_search_call_item(
                    &self.ws_item_id,
                    &self.ws_query,
                    &self.ws_queries,
                    &self.ws_sources,
                ));
            } else if let Some(r) = self.completed_reasoning.get(&index) {
                let mut item =
                    br#"{"id":"","type":"reasoning","encrypted_content":"","summary":[{"type":"summary_text","text":""}]}"#.to_vec();
                gj::set_str(&mut item, "id", &r.id);
                gj::set_str(&mut item, "encrypted_content", &r.signature);
                gj::set_str(&mut item, "summary.0.text", &r.text);
                outputs.push(item);
            } else if let Some(m) = self.completed_messages.get(&index) {
                outputs.push(message_item(&m.id, &m.text, m.status, &m.annotations));
            } else if let Some((id, signature)) = self.detached_reasoning.get(&index) {
                let mut item = br#"{"id":"","type":"reasoning","encrypted_content":"","summary":[]}"#.to_vec();
                gj::set_str(&mut item, "id", id);
                gj::set_str(&mut item, "encrypted_content", signature);
                outputs.push(item);
            } else if let Some(call_id) = self.func_call_ids.get(&index).filter(|c| !c.is_empty()) {
                let name = self.func_names.get(&index).cloned().unwrap_or_default();
                let namespace = self.func_namespaces.get(&index).cloned().unwrap_or_default();
                if self.func_tool_search.contains(&index) {
                    let args = self
                        .func_args
                        .get(&index)
                        .filter(|a| !a.is_empty())
                        .cloned()
                        .unwrap_or(b"{}".to_vec());
                    outputs.push(tool_search_call_item(call_id, status, &args));
                } else if self.func_custom.get(&index).copied().unwrap_or(false) {
                    let input = self.func_input.get(&index).cloned().unwrap_or_default();
                    outputs.push(custom_call_item(call_id, &input, &name, &namespace));
                } else {
                    let args = self
                        .func_args
                        .get(&index)
                        .filter(|a| !a.is_empty())
                        .cloned()
                        .unwrap_or(b"{}".to_vec());
                    outputs.push(function_call_item(call_id, &args, &name, &namespace));
                }
            }
        }
        if !outputs.is_empty() {
            gj::set_raw(&mut completed, "response.output", gj::join(&outputs));
        }
        if self.ws_done {
            gj::set_int(&mut completed, "response.tool_usage.web_search.num_requests", 1);
        }
        if self.usage.present {
            gj::set_raw(&mut completed, "response.usage", self.usage.json());
        }
        out.push(event(event_type, &completed));
        self.completed = true;
    }
}

impl GoStream for State {
    fn line(&mut self, line: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
        let mut raw = line;
        if let Some(rest) = raw.strip_prefix(b"data:") {
            raw = trim_space(rest);
        }
        let raw = trim_space(raw);
        if raw.is_empty() || self.completed {
            return Ok(vec![]);
        }
        let done = raw == b"[DONE]";
        let raw: &[u8] = if done {
            if !self.started {
                return Ok(vec![]);
            }
            if self.finish_reason.is_empty() {
                self.finish_reason = b"STOP".to_vec();
            }
            b"{}"
        } else {
            raw
        };
        let parsed = gj::parse(raw);
        if !parsed.exists() {
            return Ok(vec![]);
        }
        let root = unwrap_response_root(parsed);
        let has_usage = self.usage.merge(&root);
        self.message_status = "completed";
        let mut out = vec![];
        if !self.started {
            self.start(&root, &mut out);
        }
        self.chunk_finish_reason = root.get("candidates.0.finishReason").bytes().into_owned();
        let gm = ws::grounding_metadata(&root);
        if gm.exists() {
            self.grounding_frame(&gm, &mut out);
        }
        let parts = root.get("candidates.0.content.parts");
        if parts.is_array() {
            let valid = gj::valid(raw);
            for (index, part) in parts.array().iter().enumerate() {
                if !self.part(index as i64, part, valid, &mut out) {
                    break;
                }
            }
        }
        if self.completed {
            return Ok(out);
        }
        let finish_reason = root.get("candidates.0.finishReason").bytes();
        if !finish_reason.is_empty() && self.finish_reason.is_empty() {
            self.finish_reason = finish_reason.into_owned();
        }
        if !self.finish_reason.is_empty() {
            self.finish(done, has_usage, &mut out);
        }
        Ok(out)
    }

    fn report_usage_only(&mut self) {
        self.usage.reported = true;
    }

    fn tool_input_failed(&self) -> bool {
        self.tool_error.is_some()
    }

    /// FinalizeToolInput: a patch-enabled stream that ends without its terminator fails.
    fn finalize_tool_input(&mut self) -> Vec<Vec<u8>> {
        if self.tool_error.is_some() || self.completed {
            return vec![];
        }
        // A validated source finish remains valid while Responses waits for usage.
        if !self.finish_reason.is_empty() {
            match self.evidence.pending_identity_error(&self.identities) {
                None => return vec![],
                Some(err) => self.tool_error = Some(err),
            }
        }
        if !self.identities.values().any(|i| i.apply_patch) {
            return vec![];
        }
        let mut out = vec![];
        self.failed(
            "upstream apply_patch stream ended before protocol completion".into(),
            &mut out,
        );
        out
    }
}
