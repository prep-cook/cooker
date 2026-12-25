//! The Gemini response side.

use super::*;

// ---------------------------------------------------------------------------------------
// Responses

/// ConvertAnthropicResponseToGeminiParams.
#[derive(Default)]
struct State {
    pub(super) model: Vec<u8>,
    created_at: i64,
    response_id: Vec<u8>,
    tool_names: HashMap<i64, Vec<u8>>,
    tool_args: HashMap<i64, Vec<u8>>,
    tool_ids: HashMap<i64, Vec<u8>>,
}

pub(super) fn go_stream(ctx: &ResponseCtx<'_>) -> Box<dyn GoStream> {
    Box::new(State {
        model: ctx.model.as_bytes().to_vec(),
        ..State::default()
    })
}

fn replay_signature(signature: &[u8]) -> String {
    gemini_replay_signature_or_bypass(signature, BlockKind::GeminiModelPart)
}

fn signature_part(signature: &[u8]) -> Vec<u8> {
    let mut part = br#"{"thought":true,"thoughtSignature":""}"#.to_vec();
    gj::set_str(&mut part, "thoughtSignature", replay_signature(signature));
    part
}

/// The Gemini part for a text, thinking or signature delta.
fn delta_part(delta: &Res<'_>) -> Option<Vec<u8>> {
    let (template, path, value): (&[u8], &str, Vec<u8>) = match delta.get("type").bytes().as_ref() {
        b"text_delta" => (br#"{"text":""}"#, "text", string(&delta.get("text"))),
        b"thinking_delta" => (br#"{"thought":true,"text":""}"#, "text", string(&delta.get("thinking"))),
        b"signature_delta" => {
            let signature = string(&delta.get("signature"));
            return (!signature.is_empty()).then(|| signature_part(&signature));
        }
        _ => return None,
    };
    if value.is_empty() {
        return None;
    }
    let mut part = template.to_vec();
    gj::set_str(&mut part, path, &value);
    Some(part)
}

/// Gemini usage metadata (without the traffic type) from Claude usage.
fn usage_fields(target: &mut Vec<u8>, prefix: &str, usage: &Res<'_>) {
    let input = usage.get("input_tokens").int();
    let output = usage.get("output_tokens").int();
    let set = |target: &mut Vec<u8>, key: &str, value: i64| gj::set_int(target, &format!("{prefix}{key}"), value);
    set(target, "promptTokenCount", input);
    set(target, "candidatesTokenCount", output);
    set(target, "totalTokenCount", input.wrapping_add(output));
    let creation = usage.get("cache_creation_input_tokens");
    if creation.exists() {
        set(target, "cachedContentTokenCount", creation.int());
    }
    let read = usage.get("cache_read_input_tokens");
    if read.exists() {
        set(
            target,
            "cachedContentTokenCount",
            creation.int().wrapping_add(read.int()),
        );
    }
    let thinking = usage.get("thinking_tokens");
    if thinking.exists() {
        set(target, "thoughtsTokenCount", thinking.int());
    }
    gj::set_str(target, &format!("{prefix}trafficType"), "PROVISIONED_THROUGHPUT");
}

impl State {
    /// The function call completed by a content_block_stop, if any.
    fn finish_tool(&mut self, index: i64) -> Option<Vec<u8>> {
        let name = self.tool_names.get(&index).cloned().unwrap_or_default();
        let args = self
            .tool_args
            .get(&index)
            .map(|a| trim_space(a).to_vec())
            .unwrap_or_default();
        let id = self.tool_ids.get(&index).cloned().unwrap_or_default();
        if name.is_empty() && args.is_empty() {
            return None;
        }
        let mut call = br#"{"functionCall":{"name":"","args":{}}}"#.to_vec();
        if !name.is_empty() {
            gj::set_str(&mut call, "functionCall.name", &name);
        }
        if !args.is_empty() {
            gj::set_raw(&mut call, "functionCall.args", &args);
        }
        if !id.is_empty() {
            gj::set_str(&mut call, "functionCall.id", &id);
        }
        self.tool_args.remove(&index);
        self.tool_names.remove(&index);
        self.tool_ids.remove(&index);
        Some(call)
    }

    /// A tool_use block's name and ID (content_block_start).
    fn start_tool(&mut self, index: i64, block: &Res<'_>) {
        let name = block.get("name");
        if name.exists() {
            self.tool_names.insert(index, name.bytes().into_owned());
        }
        let id = string(&block.get("id"));
        if !id.is_empty() {
            self.tool_ids.insert(index, id);
        }
    }

    fn append_args(&mut self, index: i64, delta: &Res<'_>) {
        let args = self.tool_args.entry(index).or_default();
        let partial = delta.get("partial_json");
        if partial.exists() {
            args.extend_from_slice(&partial.bytes());
        }
    }
}

impl GoStream for State {
    /// ConvertClaudeResponseToGemini: one `data:` line at a time.
    fn line(&mut self, line: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
        let Some(payload) = line.strip_prefix(b"data:") else {
            return Ok(vec![]);
        };
        let root = gj::parse(trim_space(payload));
        let mut template = br#"{"candidates":[{"content":{"role":"model","parts":[]}}],"usageMetadata":{"trafficType":"PROVISIONED_THROUGHPUT"},"modelVersion":"","createTime":"","responseId":""}"#.to_vec();
        if !self.model.is_empty() {
            gj::set_str(&mut template, "modelVersion", &self.model);
        }
        if !self.response_id.is_empty() {
            gj::set_str(&mut template, "responseId", &self.response_id);
        }
        if self.created_at == 0 {
            self.created_at = now_unix();
        }
        // ponytail: Go formats createTime in the process's local zone; this assumes UTC.
        gj::set_str(&mut template, "createTime", format_rfc3339_utc(self.created_at));
        let index = root.get("index").int();
        let add_part = |template: &mut Vec<u8>, part: &[u8]| {
            gj::set_raw(template, "candidates.0.content.parts.-1", part);
        };
        Ok(match root.get("type").bytes().as_ref() {
            b"message_start" => {
                let message = root.get("message");
                if message.exists() {
                    self.response_id = string(&message.get("id"));
                    self.model = string(&message.get("model"));
                }
                vec![]
            }
            b"content_block_start" => {
                let block = root.get("content_block");
                match block.get("type").bytes().as_ref() {
                    b"tool_use" => {
                        self.start_tool(index, &block);
                        vec![]
                    }
                    b"thinking" => {
                        let signature = string(&block.get("signature"));
                        if signature.is_empty() {
                            vec![]
                        } else {
                            add_part(&mut template, &signature_part(&signature));
                            vec![template]
                        }
                    }
                    _ => vec![],
                }
            }
            b"content_block_delta" => {
                let delta = root.get("delta");
                if delta.get("type").bytes().as_ref() == b"input_json_delta" {
                    self.append_args(index, &delta);
                    return Ok(vec![]);
                }
                if let Some(part) = delta_part(&delta) {
                    add_part(&mut template, &part);
                }
                vec![template]
            }
            b"content_block_stop" => match self.finish_tool(index) {
                Some(call) => {
                    add_part(&mut template, &call);
                    gj::set_str(&mut template, "candidates.0.finishReason", "STOP");
                    vec![template]
                }
                None => vec![],
            },
            b"message_delta" => {
                let reason = root.get("delta.stop_reason");
                if reason.exists() {
                    let mapped = if reason.bytes().as_ref() == b"max_tokens" {
                        "MAX_TOKENS"
                    } else {
                        "STOP"
                    };
                    gj::set_str(&mut template, "candidates.0.finishReason", mapped);
                }
                let usage = root.get("usage");
                if usage.exists() {
                    usage_fields(&mut template, "usageMetadata.", &usage);
                }
                gj::set_str(&mut template, "candidates.0.finishReason", "STOP");
                vec![template]
            }
            b"error" => {
                let mut message = string(&root.get("error.message"));
                if message.is_empty() {
                    message = b"Unknown error occurred".to_vec();
                }
                let mut error = br#"{"error":{"code":400,"message":"","status":"INVALID_ARGUMENT"}}"#.to_vec();
                gj::set_str(&mut error, "error.message", &message);
                vec![error]
            }
            _ => vec![],
        })
    }
}

/// consolidateParts: adjacent text parts merge, as do adjacent thought parts (keeping
/// the last signature).
fn consolidate(parts: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    let mut out = vec![];
    let (mut text, mut thought, mut signature) = (vec![], vec![], vec![]);
    let (mut has_text, mut has_thought) = (false, false);
    let flush_text = |out: &mut Vec<Vec<u8>>, text: &mut Vec<u8>, has_text: &mut bool| {
        if *has_text && !text.is_empty() {
            let mut part = br#"{"text":""}"#.to_vec();
            gj::set_str(&mut part, "text", &*text);
            out.push(part);
            text.clear();
            *has_text = false;
        }
    };
    let flush_thought =
        |out: &mut Vec<Vec<u8>>, thought: &mut Vec<u8>, signature: &mut Vec<u8>, has_thought: &mut bool| {
            if *has_thought && (!thought.is_empty() || !signature.is_empty()) {
                let mut part = br#"{"thought":true,"text":""}"#.to_vec();
                gj::set_str(&mut part, "text", &*thought);
                if !signature.is_empty() {
                    gj::set_str(&mut part, "thoughtSignature", &*signature);
                }
                out.push(part);
                thought.clear();
                signature.clear();
                *has_thought = false;
            }
        };
    for raw in parts {
        let part = gj::parse(&raw);
        let part_text = part.get("text");
        if !part.is_object() {
            flush_text(&mut out, &mut text, &mut has_text);
            flush_thought(&mut out, &mut thought, &mut signature, &mut has_thought);
            out.push(raw);
        } else if part.get("thought").kind == Kind::True {
            flush_text(&mut out, &mut text, &mut has_text);
            if part_text.kind == Kind::String {
                thought.extend_from_slice(&part_text.bytes());
                has_thought = true;
            }
            let sig = part.get("thoughtSignature");
            if sig.kind == Kind::String && !sig.bytes().is_empty() {
                signature = sig.bytes().into_owned();
                has_thought = true;
            }
        } else if part_text.kind == Kind::String {
            flush_thought(&mut out, &mut thought, &mut signature, &mut has_thought);
            text.extend_from_slice(&part_text.bytes());
            has_text = true;
        } else {
            flush_text(&mut out, &mut text, &mut has_text);
            flush_thought(&mut out, &mut thought, &mut signature, &mut has_thought);
            out.push(raw);
        }
    }
    flush_thought(&mut out, &mut thought, &mut signature, &mut has_thought);
    flush_text(&mut out, &mut text, &mut has_text);
    out
}

/// ConvertClaudeResponseToGeminiNonStream: a buffered Claude stream as one response.
pub(super) fn non_stream(ctx: &ResponseCtx<'_>, body: &[u8]) -> Result<Vec<u8>, Error> {
    let mut template = br#"{"candidates":[{"content":{"role":"model","parts":[]},"finishReason":"STOP"}],"usageMetadata":{"trafficType":"PROVISIONED_THROUGHPUT"},"modelVersion":"","createTime":"","responseId":""}"#.to_vec();
    gj::set_str(&mut template, "modelVersion", ctx.model);
    let mut st = State::default();
    let mut parts = vec![];
    let mut usage_json: Option<Vec<u8>> = None;
    let (mut response_id, mut created_at) = (vec![], 0);
    for line in body.split(|&c| c == b'\n') {
        let end = line.iter().rposition(|&c| c != b'\r').map_or(0, |i| i + 1);
        let line = &line[..end];
        let Some(payload) = line.strip_prefix(b"data:") else {
            continue;
        };
        let payload = trim_space(payload);
        if payload.is_empty() {
            continue;
        }
        let root = gj::parse(payload);
        let index = root.get("index").int();
        match root.get("type").bytes().as_ref() {
            b"message_start" => {
                let message = root.get("message");
                if message.exists() {
                    response_id = string(&message.get("id"));
                    created_at = now_unix();
                }
            }
            b"content_block_start" => {
                let block = root.get("content_block");
                match block.get("type").bytes().as_ref() {
                    b"tool_use" => st.start_tool(index, &block),
                    b"thinking" => {
                        let signature = string(&block.get("signature"));
                        if !signature.is_empty() {
                            parts.push(signature_part(&signature));
                        }
                    }
                    _ => {}
                }
            }
            b"content_block_delta" => {
                let delta = root.get("delta");
                if delta.get("type").bytes().as_ref() == b"input_json_delta" {
                    st.append_args(index, &delta);
                } else {
                    parts.extend(delta_part(&delta));
                }
            }
            b"content_block_stop" => parts.extend(st.finish_tool(index)),
            b"message_delta" => {
                let usage = root.get("usage");
                if usage.exists() {
                    let mut json = b"{}".to_vec();
                    usage_fields(&mut json, "", &usage);
                    usage_json = Some(json);
                }
            }
            _ => {}
        }
    }
    if !response_id.is_empty() {
        gj::set_str(&mut template, "responseId", &response_id);
    }
    if created_at > 0 {
        gj::set_str(&mut template, "createTime", format_rfc3339_utc(created_at));
    }
    let parts = consolidate(parts);
    if !parts.is_empty() {
        gj::set_raw(&mut template, "candidates.0.content.parts", gj::join(&parts));
    }
    if let Some(usage) = usage_json {
        gj::set_raw(&mut template, "usageMetadata", usage);
    }
    Ok(template)
}
