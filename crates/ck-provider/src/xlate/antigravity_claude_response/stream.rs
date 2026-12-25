//! The streaming response translator.

use super::*;

// ---------------------------------------------------------------------------------------
// Stream

pub(crate) fn go_stream(ctx: &ResponseCtx<'_>) -> Box<dyn GoStream> {
    Box::new(Stream {
        model: model_name(ctx.translated_request),
        names: disambiguated_tool_name_map(ctx.original_request),
        web_search_mode: translates_grounding(ctx.original_request, ctx.translated_request),
        ..Stream::default()
    })
}

/// The latest value the upstream sent for each usage count, zero included; `None` until a
/// usage object carries that count.
#[derive(Clone, Copy, Default, PartialEq)]
pub(super) struct Sent {
    prompt: Option<i64>,
    cached: Option<i64>,
    candidates: Option<i64>,
    thoughts: Option<i64>,
    tool_use: Option<i64>,
    total: Option<i64>,
}

impl Sent {
    /// Takes each count the line's usage object carries, terminal (`usageMetadata`) or
    /// non-terminal (`cpaUsageMetadata`); a count the object leaves out keeps its last value.
    pub(super) fn merge(&mut self, raw: &[u8]) {
        let Some(usage) = ["response.usageMetadata", "response.cpaUsageMetadata"]
            .into_iter()
            .map(|path| gj::get(raw, path))
            .find(|usage| usage.exists())
        else {
            return;
        };
        for (field, key) in [
            (&mut self.prompt, "promptTokenCount"),
            (&mut self.cached, "cachedContentTokenCount"),
            (&mut self.candidates, "candidatesTokenCount"),
            (&mut self.thoughts, "thoughtsTokenCount"),
            (&mut self.tool_use, "toolUsePromptTokenCount"),
            (&mut self.total, "totalTokenCount"),
        ] {
            let value = usage.get(key);
            if value.exists() {
                *field = Some(value.int());
            }
        }
    }

    /// The Anthropic usage object of these counts: input leaves the cache out (Go 912a038b)
    /// and output is candidates plus thoughts. The total, which Anthropic usage has no member
    /// for, goes to the gateway's `x_ck.total_tokens`. A count the upstream did not send stays
    /// out, and nothing is derived from the total. A tool-use prompt, which has no member either,
    /// is counted in the total when the upstream left that out.
    pub(super) fn usage(&self) -> Vec<u8> {
        let mut usage = b"{}".to_vec();
        if let Some(prompt) = self.prompt {
            let input = prompt.wrapping_sub(self.cached.unwrap_or(0)).max(0);
            gj::set_int(&mut usage, "input_tokens", input);
        }
        if let Some(cached) = self.cached {
            gj::set_int(&mut usage, "cache_read_input_tokens", cached);
        }
        if self.candidates.is_some() || self.thoughts.is_some() {
            let output = self.candidates.unwrap_or(0).wrapping_add(self.thoughts.unwrap_or(0));
            gj::set_int(&mut usage, "output_tokens", output);
        }
        let counts = [self.prompt, self.candidates, self.thoughts, self.tool_use];
        let summed = self
            .tool_use
            .map(|_| counts.into_iter().flatten().fold(0, i64::wrapping_add));
        if let Some(total) = self.total.or(summed) {
            gj::set_int(&mut usage, "x_ck.total_tokens", total);
        }
        usage
    }
}

/// Params of ConvertAntigravityResponseToClaude.
#[derive(Default)]
struct Stream {
    pub(super) model: String,
    names: HashMap<Vec<u8>, Vec<u8>>,
    web_search_mode: bool,
    /// Usage events hold only the counts the upstream sent (`report_usage_only`).
    reported_usage: bool,
    /// The latest count of each usage field the upstream sent, in reported-only mode.
    sent: Sent,
    /// What the last usage event carried, in reported-only mode.
    emitted: Option<Sent>,
    pub(super) out: Vec<u8>,
    has_first_response: bool,
    response_type: u8,
    pub(super) index: i64,
    has_finish_reason: bool,
    finish_reason: Vec<u8>,
    has_usage: bool,
    prompt_tokens: i64,
    candidates_tokens: i64,
    thoughts_tokens: i64,
    pub(super) total_tokens: i64,
    cached_tokens: i64,
    sent_final: bool,
    has_tool_use: bool,
    has_content: bool,
    has_semantic: bool,
    last_semantic_kind: &'static str,
    has_web_search_tool: bool,
    pub(super) web_search_requests: i64,
    web_search_text: Vec<u8>,
    thinking_text: Vec<u8>,
    thinking_signed: bool,
}

impl Stream {
    fn event(&mut self, event: &str, payload: &[u8]) {
        push_event(&mut self.out, event, payload);
    }

    fn stop_event(&mut self) {
        let payload = format!(r#"{{"type":"content_block_stop","index":{}}}"#, self.index);
        self.event("content_block_stop", payload.as_bytes());
    }

    fn delta(&mut self, delta_json: &str, path: &str, value: &[u8]) {
        let mut data = format!(
            r#"{{"type":"content_block_delta","index":{},"delta":{delta_json}}}"#,
            self.index
        )
        .into_bytes();
        gj::set_str(&mut data, path, value);
        self.event("content_block_delta", &data);
    }

    fn start_block(&mut self, block_json: &str) {
        let payload = format!(
            r#"{{"type":"content_block_start","index":{},"content_block":{block_json}}}"#,
            self.index
        );
        self.event("content_block_start", payload.as_bytes());
    }

    fn signature_delta(&mut self, signature: &[u8], direction: &str, target: &str) {
        let value = carrier_value(&self.model, signature, direction, target);
        self.delta(
            r#"{"type":"signature_delta","signature":""}"#,
            "delta.signature",
            &value,
        );
        self.thinking_signed = true;
        self.has_content = true;
    }

    /// appendThinkingSignature: also caches the signature for the thinking text so far.
    pub(super) fn thinking_signature(&mut self, signature: &[u8], direction: &str, target: &str) {
        if signature.is_empty() || self.response_type != THINKING {
            return;
        }
        if !self.thinking_text.is_empty() {
            let text = std::mem::take(&mut self.thinking_text);
            cache_signature(&self.model, &text, signature);
        }
        self.signature_delta(signature, direction, target);
    }

    /// closeCurrentBlock.
    fn close_block(&mut self) {
        if self.response_type == NONE {
            return;
        }
        self.stop_event();
        self.index += 1;
        self.response_type = NONE;
        self.thinking_signed = false;
    }

    /// appendPartSignature: the open unsigned thinking block takes it; a trailing text
    /// signature is only cached; otherwise it goes on an empty thinking carrier block
    /// (true).
    fn part_signature(&mut self, signature: &[u8], direction: &str, target: &str) -> bool {
        if signature.is_empty() {
            return false;
        }
        if self.response_type == THINKING && !self.thinking_signed {
            self.thinking_signature(signature, direction, target);
            return false;
        }
        if direction == PREVIOUS && target == TEXT {
            cache_signature(&self.model, b"", signature);
            return false;
        }
        self.close_block();
        self.start_block(r#"{"type":"thinking","thinking":""}"#);
        self.response_type = THINKING;
        self.thinking_signed = false;
        self.has_content = true;
        self.signature_delta(signature, direction, target);
        true
    }

    fn part(&mut self, part: &Res<'_>) {
        let text = part.get("text");
        let call = part.get("functionCall");
        let mut signature = part.get("thoughtSignature");
        if !signature.exists() {
            signature = part.get("thought_signature");
        }
        let signature_bytes = signature.bytes().into_owned();
        let has_signature = signature.exists() && !signature_bytes.is_empty() && !call.exists();
        if has_signature && text.bytes().is_empty() {
            let (direction, target) = if self.has_semantic {
                (PREVIOUS, self.last_semantic_kind)
            } else {
                (NEXT, ANY)
            };
            self.part_signature(&signature_bytes, direction, target);
            return;
        }
        if text.exists() {
            let text = text.bytes().into_owned();
            if part.get("thought").bool() {
                if !text.is_empty() {
                    self.has_semantic = true;
                    self.last_semantic_kind = TEXT;
                    if self.response_type == THINKING && self.thinking_signed {
                        self.close_block();
                    }
                    if self.response_type == THINKING {
                        self.thinking_text.extend_from_slice(&text);
                        self.delta(r#"{"type":"thinking_delta","thinking":""}"#, "delta.thinking", &text);
                        self.has_content = true;
                    } else {
                        if self.response_type != NONE {
                            self.stop_event();
                            self.index += 1;
                        }
                        self.start_block(r#"{"type":"thinking","thinking":""}"#);
                        self.thinking_signed = false;
                        self.delta(r#"{"type":"thinking_delta","thinking":""}"#, "delta.thinking", &text);
                        self.response_type = THINKING;
                        self.has_content = true;
                        self.thinking_text = text.clone();
                    }
                }
                if has_signature {
                    self.thinking_signature(&signature_bytes, STANDALONE, TEXT);
                }
                return;
            }
            let targets_visible = has_signature && self.part_signature(&signature_bytes, NEXT, TEXT);
            if self.response_type == CONTENT {
                self.delta(r#"{"type":"text_delta","text":""}"#, "delta.text", &text);
                self.has_content = true;
            } else if !text.is_empty() {
                if self.response_type != NONE {
                    self.stop_event();
                    self.index += 1;
                }
                self.start_block(r#"{"type":"text","text":""}"#);
                self.delta(r#"{"type":"text_delta","text":""}"#, "delta.text", &text);
                self.response_type = CONTENT;
                self.has_content = true;
            }
            if !text.is_empty() {
                self.has_semantic = true;
                self.last_semantic_kind = TEXT;
                if targets_visible {
                    self.close_block();
                }
            }
            return;
        }
        if !call.exists() {
            return;
        }
        if model_group(&self.model) != "claude" {
            self.part_signature(&signature_bytes, NEXT, FUNCTION);
        }
        self.has_tool_use = true;
        let name = restore_sanitized_tool_name(Some(&self.names), &call.get("name").bytes());
        if self.response_type == FUNCTION_CALL {
            self.stop_event();
            self.index += 1;
            self.response_type = NONE;
        }
        if self.response_type != NONE {
            self.stop_event();
            self.index += 1;
        }
        let mut data = format!(
            r#"{{"type":"content_block_start","index":{},"content_block":{{"type":"tool_use","id":"","name":"","input":{{}}}}}}"#,
            self.index
        )
        .into_bytes();
        let n = TOOL_USE_IDS.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        let fallback = [&name[..], format!("-{}-{n}", now_nanos()).as_bytes()].concat();
        gj::set_str(
            &mut data,
            "content_block.id",
            tool_use_id(&self.model, &call, &fallback),
        );
        gj::set_str(&mut data, "content_block.name", &name);
        if model_group(&self.model) == "claude" && !signature_bytes.is_empty() {
            gj::set_str(&mut data, "content_block.signature", &signature_bytes);
        }
        self.event("content_block_start", &data);
        let args = call.get("args");
        if args.exists() {
            self.delta(
                r#"{"type":"input_json_delta","partial_json":""}"#,
                "delta.partial_json",
                &args.raw,
            );
        }
        self.response_type = FUNCTION_CALL;
        self.has_content = true;
        self.has_semantic = true;
        self.last_semantic_kind = FUNCTION;
    }

    /// appendFinalEvents.
    fn final_events(&mut self, force: bool) {
        if self.sent_final || (!self.has_usage && !force) || !self.has_content {
            return;
        }
        if self.response_type != NONE {
            self.stop_event();
            self.response_type = NONE;
        }
        let stop_reason = if self.has_tool_use {
            "tool_use"
        } else if self.finish_reason == b"MAX_TOKENS" {
            "max_tokens"
        } else {
            "end_turn"
        };
        let mut output = self.candidates_tokens.wrapping_add(self.thoughts_tokens);
        if output == 0 && self.total_tokens > 0 {
            // The total includes the cached tokens input_tokens leave out (Go 912a038b).
            output = self
                .total_tokens
                .wrapping_sub(self.prompt_tokens.wrapping_add(self.cached_tokens))
                .max(0);
        }
        let mut delta = format!(
            r#"{{"type":"message_delta","delta":{{"stop_reason":"{stop_reason}","stop_sequence":null}},"usage":{{"input_tokens":{},"output_tokens":{output}}}}}"#,
            self.prompt_tokens
        )
        .into_bytes();
        if self.web_search_requests > 0 {
            gj::set_int(
                &mut delta,
                "usage.server_tool_use.web_search_requests",
                self.web_search_requests,
            );
        }
        if self.cached_tokens > 0 {
            gj::set_int(&mut delta, "usage.cache_read_input_tokens", self.cached_tokens);
        }
        if self.reported_usage {
            // Only the counts the upstream sent, whether the stream completes or is cut
            // (owner ruling P7-4-1, 2026-11-16).
            let mut usage = self.sent.usage();
            if self.web_search_requests > 0 {
                gj::set_int(
                    &mut usage,
                    "server_tool_use.web_search_requests",
                    self.web_search_requests,
                );
            }
            gj::set_raw(&mut delta, "usage", &usage);
            self.emitted = Some(self.sent);
        }
        self.event("message_delta", &delta);
        self.sent_final = true;
    }

    /// A usage-only `message_delta`: `stop_reason` stays null, so the message goes on or
    /// keeps the reason it ended with.
    fn usage_delta(&mut self, usage: &[u8]) {
        let mut delta = br#"{"type":"message_delta","delta":{"stop_reason":null,"stop_sequence":null}}"#.to_vec();
        gj::set_raw(&mut delta, "usage", usage);
        self.event("message_delta", &delta);
    }

    fn translate(&mut self, raw: &[u8]) -> Vec<Vec<u8>> {
        if raw == b"[DONE]" {
            if self.has_first_response && !self.has_content {
                self.start_block(r#"{"type":"text","text":""}"#);
                self.response_type = CONTENT;
                self.has_content = true;
            }
            if !self.has_content {
                return vec![];
            }
            self.final_events(true);
            self.event("message_stop", br#"{"type":"message_stop"}"#);
            return vec![std::mem::take(&mut self.out)];
        }
        let root = gj::parse(raw);
        if self.reported_usage {
            self.sent.merge(raw);
        }
        if !self.has_first_response {
            let mut start = br#"{"type": "message_start", "message": {"id": "msg_1nZdL29xx5MUA1yADyHTEsnR8uuvGzszyY", "type": "message", "role": "assistant", "content": [], "model": "claude-3-5-sonnet-20241022", "stop_reason": null, "stop_sequence": null, "usage": {"input_tokens": 0, "output_tokens": 0}}}"#.to_vec();
            if self.reported_usage {
                gj::set_raw(&mut start, "message.usage", self.sent.usage());
                self.emitted = Some(self.sent);
            } else {
                let prompt = gj::get(raw, "response.cpaUsageMetadata.promptTokenCount");
                if prompt.exists() {
                    gj::set_int(&mut start, "message.usage.input_tokens", prompt.int());
                }
                let candidates = gj::get(raw, "response.cpaUsageMetadata.candidatesTokenCount");
                if candidates.exists() && !self.web_search_mode {
                    gj::set_int(&mut start, "message.usage.output_tokens", candidates.int());
                }
            }
            let version = gj::get(raw, "response.modelVersion");
            if version.exists() {
                gj::set_str(&mut start, "message.model", version.bytes());
            }
            let id = gj::get(raw, "response.responseId");
            if id.exists() {
                gj::set_str(&mut start, "message.id", id.bytes());
            }
            self.event("message_start", &start);
            self.has_first_response = true;
        }
        let mut handled_grounding = false;
        if self.web_search_mode && !self.has_web_search_tool {
            let gm = grounding_metadata(&root);
            if gm.exists() {
                let mut text = std::mem::take(&mut self.web_search_text);
                text.extend(text_content(&root));
                let mut out = std::mem::take(&mut self.out);
                self.index = web_search_stream_blocks(&mut out, self.index, &web_search_tool_use_id(), &text, &gm);
                self.out = out;
                self.has_web_search_tool = true;
                self.web_search_requests = 1;
                self.has_content = true;
                self.response_type = NONE;
                handled_grounding = true;
            }
        }
        let parts = gj::get(raw, "response.candidates.0.content.parts");
        if parts.is_array() && self.web_search_mode && !self.has_web_search_tool && !handled_grounding {
            for part in parts.array() {
                if part.get("thought").bool() || part.get("functionCall").exists() {
                    continue;
                }
                let text = part.get("text");
                if text.exists() {
                    self.web_search_text.extend_from_slice(&text.bytes());
                }
            }
        } else if parts.is_array() && !handled_grounding {
            for part in parts.array() {
                self.part(&part);
            }
        }
        let finish = gj::get(raw, "response.candidates.0.finishReason");
        if finish.exists() {
            self.has_finish_reason = true;
            self.finish_reason = finish.bytes().into_owned();
        }
        let usage = gj::get(raw, "response.usageMetadata");
        if usage.exists() {
            self.has_usage = true;
            // Go 912a038b: input_tokens leave the cache out and stop at 0; the candidates
            // fallback uses the raw prompt, which totalTokenCount includes.
            let raw_prompt = usage.get("promptTokenCount").int();
            self.cached_tokens = usage.get("cachedContentTokenCount").int();
            self.prompt_tokens = raw_prompt.wrapping_sub(self.cached_tokens).max(0);
            self.candidates_tokens = usage.get("candidatesTokenCount").int();
            self.thoughts_tokens = usage.get("thoughtsTokenCount").int();
            self.total_tokens = usage.get("totalTokenCount").int();
            if self.candidates_tokens == 0 && self.total_tokens > 0 {
                self.candidates_tokens = self
                    .total_tokens
                    .wrapping_sub(raw_prompt)
                    .wrapping_sub(self.thoughts_tokens)
                    .max(0);
            }
        }
        if self.web_search_mode
            && !self.has_web_search_tool
            && self.has_finish_reason
            && !self.web_search_text.is_empty()
        {
            let text = std::mem::take(&mut self.web_search_text);
            self.start_block(r#"{"type":"text","text":""}"#);
            self.delta(r#"{"type":"text_delta","text":""}"#, "delta.text", &text);
            self.response_type = CONTENT;
            self.has_content = true;
        }
        if self.has_usage && self.has_finish_reason {
            self.final_events(false);
        }
        vec![std::mem::take(&mut self.out)]
    }
}

impl GoStream for Stream {
    fn report_usage_only(&mut self) {
        self.reported_usage = true;
    }

    /// Usage the upstream reported since the last usage event, so a cut stream accounts it.
    fn flush_before_error(&mut self) -> Vec<Vec<u8>> {
        if !self.reported_usage || !self.has_first_response || self.emitted == Some(self.sent) {
            return vec![];
        }
        self.emitted = Some(self.sent);
        self.usage_delta(&self.sent.usage());
        vec![std::mem::take(&mut self.out)]
    }

    fn line(&mut self, line: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
        Ok(self.translate(line))
    }
}
