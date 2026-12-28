//! The non-streaming response.

use super::*;

/// ConvertAntigravityResponseToClaudeNonStream.
pub(crate) fn non_stream(ctx: &ResponseCtx<'_>, body: &[u8]) -> Result<Vec<u8>, Error> {
    let names = disambiguated_tool_name_map(ctx.original_request);
    let model = model_name(ctx.translated_request);
    let root = gj::parse(body);
    let usage = root.get("response.usageMetadata");
    let mut out = br#"{"id":"","type":"message","role":"assistant","model":"","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":0,"output_tokens":0}}"#.to_vec();
    gj::set_str(&mut out, "id", root.get("response.responseId").bytes());
    gj::set_str(&mut out, "model", root.get("response.modelVersion").bytes());
    set_usage(&mut out, &usage);
    let finish = finish_cause(&root.get("response"));
    if translates_grounding(ctx.original_request, ctx.translated_request) {
        let gm = grounding_metadata(&root);
        if gm.exists() {
            let content = web_search_content(&web_search_tool_use_id(), &text_content(&root), &gm);
            gj::set_raw(&mut out, "content", content);
            gj::set_str(&mut out, "stop_reason", stop_reason(finish.as_ref(), false));
            gj::set_int(&mut out, "usage.server_tool_use.web_search_requests", 1);
            return Ok(out);
        }
    }

    let mut acc = Blocks {
        model: &model,
        blocks: vec![],
        text: vec![],
        thinking: vec![],
        thinking_signature: vec![],
        direction: STANDALONE,
        target: TEXT,
    };
    let mut tool_ids = 0;
    let mut has_tool_call = false;
    let mut has_semantic = false;
    let mut last_kind = ANY;
    let claude_target = model_group(&model) == "claude";
    let parts = root.get("response.candidates.0.content.parts");
    if parts.is_array() {
        for part in parts.array() {
            let mut sig_res = part.get("thoughtSignature");
            if !sig_res.exists() {
                sig_res = part.get("thought_signature");
            }
            let signature = sig_res.bytes().into_owned();
            let call = part.get("functionCall");
            if call.exists() {
                let mut on_thought = false;
                if !claude_target
                    && !signature.is_empty()
                    && !acc.thinking.is_empty()
                    && acc.thinking_signature.is_empty()
                {
                    acc.thinking_signature = signature.clone();
                    acc.direction = NEXT;
                    acc.target = FUNCTION;
                    on_thought = true;
                }
                acc.flush_thinking();
                acc.flush_text();
                has_tool_call = true;
                let name = restore_sanitized_tool_name(Some(&names), &call.get("name").bytes());
                tool_ids += 1;
                if !claude_target && !signature.is_empty() && !on_thought {
                    acc.carrier(&signature, NEXT, FUNCTION);
                }
                let mut block = br#"{"type":"tool_use","id":"","name":"","input":{}}"#.to_vec();
                gj::set_str(
                    &mut block,
                    "id",
                    tool_use_id(&model, &call, format!("tool_{tool_ids}").as_bytes()),
                );
                gj::set_str(&mut block, "name", &name);
                if claude_target && !signature.is_empty() {
                    gj::set_str(&mut block, "signature", &signature);
                }
                let args = call.get("args");
                if args.exists() && !args.raw.is_empty() && gj::valid(&args.raw) && args.is_object() {
                    gj::set_raw(&mut block, "input", &args.raw);
                }
                acc.blocks.push(block);
                has_semantic = true;
                last_kind = FUNCTION;
                continue;
            }
            let text = part.get("text").bytes().into_owned();
            if part.get("thought").bool() {
                acc.flush_text();
                if !acc.thinking_signature.is_empty() {
                    acc.flush_thinking();
                }
                if !text.is_empty() {
                    acc.thinking.extend_from_slice(&text);
                    has_semantic = true;
                    last_kind = TEXT;
                }
                if !signature.is_empty() {
                    if !acc.thinking.is_empty() {
                        acc.thinking_signature = signature;
                        acc.direction = STANDALONE;
                        acc.target = TEXT;
                        acc.flush_thinking();
                    } else if has_semantic && last_kind == TEXT {
                        cache_signature(&model, b"", &signature);
                    } else if has_semantic {
                        acc.carrier(&signature, PREVIOUS, last_kind);
                    } else {
                        acc.carrier(&signature, NEXT, ANY);
                    }
                }
                continue;
            }
            let mut visible_carrier = false;
            if !signature.is_empty() {
                if !acc.thinking.is_empty() && acc.thinking_signature.is_empty() {
                    acc.thinking_signature = signature;
                    acc.direction = NEXT;
                    acc.target = TEXT;
                    acc.flush_thinking();
                } else {
                    acc.flush_thinking();
                    acc.flush_text();
                    if !text.is_empty() {
                        acc.carrier(&signature, NEXT, TEXT);
                        visible_carrier = true;
                    } else if has_semantic && last_kind == TEXT {
                        cache_signature(&model, b"", &signature);
                    } else if has_semantic {
                        acc.carrier(&signature, PREVIOUS, last_kind);
                    } else {
                        acc.carrier(&signature, NEXT, ANY);
                    }
                }
            }
            if !text.is_empty() {
                acc.flush_thinking();
                acc.text.extend_from_slice(&text);
                has_semantic = true;
                last_kind = TEXT;
                if visible_carrier {
                    acc.flush_text();
                }
            }
        }
    }
    acc.flush_thinking();
    acc.flush_text();
    if !acc.blocks.is_empty() {
        gj::set_raw(&mut out, "content", gj::join(&acc.blocks));
    }
    gj::set_str(&mut out, "stop_reason", stop_reason(finish.as_ref(), has_tool_call));
    if !usage.exists() {
        gj::delete(&mut out, "usage");
    }
    Ok(out)
}

fn set_usage(out: &mut Vec<u8>, usage: &Res<'_>) {
    let prompt = usage.get("promptTokenCount").int();
    let tool_use = usage.get("toolUsePromptTokenCount");
    let input = prompt.wrapping_add(tool_use.int());
    let cached = usage.get("cachedContentTokenCount").int();
    let total = usage.get("totalTokenCount");
    let mut output = usage
        .get("candidatesTokenCount")
        .int()
        .wrapping_add(usage.get("thoughtsTokenCount").int());
    if output == 0 && total.int() > 0 {
        output = total.int().wrapping_sub(input).max(0);
    }
    gj::set_int(out, "usage.input_tokens", input);
    gj::set_int(out, "usage.output_tokens", output);
    if cached > 0 {
        gj::set_int(out, "usage.cache_read_input_tokens", cached);
    }
    if tool_use.exists() && total.exists() {
        gj::set_int(out, "usage.x_ck.total_tokens", total.int());
    }
}

/// The non-stream content blocks being assembled.
struct Blocks<'a> {
    pub(super) model: &'a str,
    pub(super) blocks: Vec<Vec<u8>>,
    pub(super) text: Vec<u8>,
    pub(super) thinking: Vec<u8>,
    pub(super) thinking_signature: Vec<u8>,
    pub(super) direction: &'static str,
    pub(super) target: &'static str,
}

impl Blocks<'_> {
    fn flush_text(&mut self) {
        if self.text.is_empty() {
            return;
        }
        let mut block = br#"{"type":"text","text":""}"#.to_vec();
        gj::set_str(&mut block, "text", std::mem::take(&mut self.text));
        self.blocks.push(block);
    }

    fn flush_thinking(&mut self) {
        if self.thinking.is_empty() && self.thinking_signature.is_empty() {
            return;
        }
        let mut block = br#"{"type":"thinking","thinking":""}"#.to_vec();
        gj::set_str(&mut block, "thinking", std::mem::take(&mut self.thinking));
        let signature = std::mem::take(&mut self.thinking_signature);
        if !signature.is_empty() {
            gj::set_str(
                &mut block,
                "signature",
                carrier_value(self.model, &signature, self.direction, self.target),
            );
        }
        self.blocks.push(block);
        self.direction = STANDALONE;
        self.target = TEXT;
    }

    /// An empty thinking block carrying a signature.
    fn carrier(&mut self, signature: &[u8], direction: &str, target: &str) {
        if signature.is_empty() {
            return;
        }
        let mut carrier = br#"{"type":"thinking","thinking":"","signature":""}"#.to_vec();
        gj::set_str(
            &mut carrier,
            "signature",
            carrier_value(self.model, signature, direction, target),
        );
        self.blocks.push(carrier);
    }
}
