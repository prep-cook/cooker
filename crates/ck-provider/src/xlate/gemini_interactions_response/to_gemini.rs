//! Interactions responses as Gemini responses.

use super::*;

// ---------------------------------------------------------------------------------------
// Interactions -> Gemini

/// interactionsToGeminiStreamState.
#[derive(Default)]
struct ToGemini {
    request_model: Vec<u8>,
    pub(super) id: Vec<u8>,
    pub(super) model: Vec<u8>,
    service_tier: Vec<u8>,
    names: HashMap<i64, Vec<u8>>,
    ids: HashMap<i64, Vec<u8>>,
    signatures: HashMap<i64, Vec<u8>>,
}

pub(crate) fn interactions_to_gemini_stream(ctx: &ResponseCtx<'_>) -> Box<dyn GoStream> {
    Box::new(ToGemini {
        request_model: ctx.model.as_bytes().to_vec(),
        model: ctx.model.as_bytes().to_vec(),
        ..ToGemini::default()
    })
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

/// interactionsGeminiSSEPayload: a JSON payload as is, else the `data:` lines joined.
pub(super) fn sse_payload(raw: &[u8]) -> Vec<u8> {
    let trimmed = trim_space(raw);
    if trimmed.is_empty() || trimmed == b"[DONE]" {
        return vec![];
    }
    if trimmed.starts_with(b"{") {
        return trimmed.to_vec();
    }
    let mut payload = vec![];
    for line in trimmed.split(|&c| c == b'\n') {
        let Some(data) = trim_space(line).strip_prefix(b"data:") else {
            continue;
        };
        let data = trim_space(data);
        if data.is_empty() || data == b"[DONE]" {
            continue;
        }
        if !payload.is_empty() {
            payload.push(b'\n');
        }
        payload.extend_from_slice(data);
    }
    payload
}

/// interactionsUsageInt.
fn usage_value(usage: &Res<'_>, paths: &[&str]) -> Option<i64> {
    let value = first_existing(usage, paths);
    value.exists().then(|| value.int())
}

/// setGeminiUsageMetadataFromInteractionsUsage.
fn set_gemini_usage(out: &mut Vec<u8>, usage: &Res<'_>) {
    if !usage.exists() {
        return;
    }
    let input = usage_value(usage, &["input_tokens", "total_input_tokens"]);
    let output = usage_value(usage, &["output_tokens", "total_output_tokens"]);
    if let Some(input) = input {
        gj::set_int(out, "usageMetadata.promptTokenCount", input);
        gj::set_raw(
            out,
            "usageMetadata.promptTokensDetails",
            format!(r#"[{{"modality":"TEXT","tokenCount":{input}}}]"#),
        );
    }
    if let Some(output) = output {
        gj::set_int(out, "usageMetadata.candidatesTokenCount", output);
    }
    match usage_value(usage, &["total_tokens"]) {
        Some(total) => {
            gj::set_int(out, "usageMetadata.totalTokenCount", total);
        }
        None if input.is_some() || output.is_some() => {
            let total = input.unwrap_or(0).wrapping_add(output.unwrap_or(0));
            gj::set_int(out, "usageMetadata.totalTokenCount", total);
        }
        None => {}
    }
    if let Some(thoughts) = usage_value(usage, &["reasoning_tokens", "total_thought_tokens"]) {
        gj::set_int(out, "usageMetadata.thoughtsTokenCount", thoughts);
    }
    if let Some(cached) = usage_value(usage, &["cached_tokens", "total_cached_tokens"]) {
        gj::set_int(out, "usageMetadata.cachedContentTokenCount", cached);
    }
}

impl ToGemini {
    /// buildInteractionsGeminiChunk.
    fn chunk(&self, parts: Vec<Vec<u8>>, finish: &str, usage: &Res<'_>, include_empty: bool) -> Vec<u8> {
        let mut out = br#"{"candidates":[{"content":{"parts":[],"role":"model"},"index":0}]}"#.to_vec();
        let mut parts = parts;
        if parts.is_empty() && include_empty {
            parts.push(text_part(b"", false));
        }
        parts.retain(|p| !p.is_empty());
        gj::set_items(&mut out, "candidates.0.content.parts", &parts);
        if !finish.is_empty() {
            gj::set_str(&mut out, "candidates.0.finishReason", finish);
        }
        let model = first_nonblank(&[&self.model, &self.request_model]);
        if !model.is_empty() {
            gj::set_str(&mut out, "modelVersion", &model);
        }
        if !self.id.is_empty() {
            gj::set_str(&mut out, "responseId", &self.id);
        }
        if !self.service_tier.is_empty() {
            gj::set_str(&mut out, "usageMetadata.serviceTier", &self.service_tier);
        }
        set_gemini_usage(&mut out, usage);
        out
    }

    /// The interaction's id and model (and service tier) into the state.
    fn adopt(&mut self, interaction: &Res<'_>, tier: bool) {
        self.id = first_nonblank(&[&self.id, &interaction.get("id").bytes()]);
        self.model = first_nonblank(&[&self.model, &interaction.get("model").bytes(), &self.request_model]);
        if tier {
            self.service_tier = first_nonblank(&[&self.service_tier, &interaction.get("service_tier").bytes()]);
        }
    }

    /// interactionsStepDeltaToGeminiChunk.
    fn step_delta(&mut self, root: &Res<'_>) -> Option<Vec<u8>> {
        let index = root.get("index").int();
        let delta = root.get("delta");
        let lookup = |map: &HashMap<i64, Vec<u8>>| map.get(&index).cloned().unwrap_or_default();
        let part = match delta.get("type").bytes().as_ref() {
            b"arguments_delta" => {
                let mut part = br#"{"functionCall":{"name":"","args":{}}}"#.to_vec();
                let name = first_nonblank(&[&lookup(&self.names), &root.get("step.name").bytes()]);
                gj::set_str(&mut part, "functionCall.name", &name);
                let id = lookup(&self.ids);
                if !id.is_empty() {
                    gj::set_str(&mut part, "functionCall.id", &id);
                }
                let signature = lookup(&self.signatures);
                if !signature.is_empty() {
                    gj::set_str(&mut part, "thoughtSignature", &signature);
                }
                let arguments = delta.get("arguments").bytes();
                let arguments = trim_space(&arguments);
                if !arguments.is_empty() && gj::valid(arguments) {
                    gj::set_raw(&mut part, "functionCall.args", arguments);
                }
                part
            }
            b"text" => {
                let text = first_nonblank(&[&delta.get("text").bytes(), &delta.get("content.text").bytes()]);
                if text.is_empty() {
                    return None;
                }
                text_part(&text, false)
            }
            b"thought_summary" => {
                let text = first_nonblank(&[&delta.get("content.text").bytes(), &delta.get("text").bytes()]);
                if text.is_empty() {
                    return None;
                }
                text_part(&text, true)
            }
            b"thought_signature" => {
                let signature = first_nonblank(&[
                    &delta.get("signature").bytes(),
                    &delta.get("thought_signature").bytes(),
                    &delta.get("thoughtSignature").bytes(),
                ]);
                if signature.is_empty() {
                    return None;
                }
                self.signatures.insert(index, signature.clone());
                let mut part = text_part(b"", true);
                gj::set_str(&mut part, "thoughtSignature", &signature);
                part
            }
            _ => return None,
        };
        Some(self.chunk(vec![part], "", &Res::default(), false))
    }
}

/// mapInteractionsErrorToGemini.
pub(super) fn gemini_error_status(code: &[u8]) -> (i64, &'static str) {
    let code = trim_space(code);
    match crate::xlate::common::go_lower(code).as_slice() {
        b"400" | b"invalid_argument" => (400, "INVALID_ARGUMENT"),
        b"401" | b"unauthenticated" => (401, "UNAUTHENTICATED"),
        b"403" | b"permission_denied" => (403, "PERMISSION_DENIED"),
        b"404" | b"not_found" => (404, "NOT_FOUND"),
        b"429" | b"resource_exhausted" | b"rate_limit_exceeded" => (429, "RESOURCE_EXHAUSTED"),
        b"499" | b"canceled" | b"cancelled" => (499, "CANCELLED"),
        b"503" | b"unavailable" => (503, "UNAVAILABLE"),
        b"504" | b"deadline_exceeded" => (504, "DEADLINE_EXCEEDED"),
        b"500" | b"internal" => (500, "INTERNAL"),
        _ => match std::str::from_utf8(code).ok().and_then(|s| s.parse::<i64>().ok()) {
            // strconv.Atoi: optional sign, decimal digits.
            Some(n) if (400..600).contains(&n) => (n, if n >= 500 { "INTERNAL" } else { "INVALID_ARGUMENT" }),
            _ => (500, "INTERNAL"),
        },
    }
}

impl GoStream for ToGemini {
    /// ConvertInteractionsResponseToGemini.
    fn line(&mut self, line: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
        let payload = sse_payload(line);
        if payload.is_empty() {
            return Ok(vec![]);
        }
        let root = gj::parse(&payload);
        if !root.exists() {
            return Ok(vec![]);
        }
        match root.get("event_type").bytes().as_ref() {
            b"interaction.created" => self.adopt(&root.get("interaction"), false),
            b"step.start" => {
                let index = root.get("index").int();
                let step = root.get("step");
                self.names.insert(index, step.get("name").bytes().into_owned());
                let id = first_nonblank(&[&step.get("call_id").bytes(), &step.get("id").bytes()]);
                self.ids.insert(index, id);
                let signature = first_nonblank(&[
                    &step.get("signature").bytes(),
                    &step.get("thoughtSignature").bytes(),
                    &step.get("thought_signature").bytes(),
                ]);
                self.signatures.insert(index, signature);
            }
            b"step.delta" => return Ok(self.step_delta(&root).into_iter().collect()),
            b"interaction.completed" | b"finish" => {
                self.adopt(&root.get("interaction"), true);
                return Ok(vec![self.chunk(vec![], "STOP", &interactions_usage(&root), true)]);
            }
            b"response.failed" | b"interaction.failed" => {
                let mut error = root.get("error");
                if !error.exists() {
                    error = root.get("interaction.error");
                }
                let mut message = error.get("message").bytes().into_owned();
                if message.is_empty() {
                    message = b"upstream error occurred".to_vec();
                }
                let code = first_nonblank(&[
                    &error.get("code").bytes(),
                    &root.get("code").bytes(),
                    &error.get("status").bytes(),
                ]);
                let (status, text) = gemini_error_status(&code);
                let mut out = br#"{"error":{"code":500,"message":"","status":"INTERNAL"}}"#.to_vec();
                gj::set_int(&mut out, "error.code", status);
                gj::set_str(&mut out, "error.message", &message);
                gj::set_str(&mut out, "error.status", text);
                return Ok(vec![out]);
            }
            _ => {}
        }
        Ok(vec![])
    }
}

/// setInteractionsGeminiRawObject.
fn set_raw_object(out: &mut Vec<u8>, path: &str, value: &Res<'_>) {
    if !value.exists() {
        gj::set_raw(out, path, b"{}");
        return;
    }
    if value.kind == Kind::String {
        let text = value.bytes();
        let raw = trim_space(&text);
        if !raw.is_empty() && gj::valid(raw) {
            gj::set_raw(out, path, raw);
            return;
        }
    }
    if !value.raw.is_empty() {
        gj::set_raw(out, path, &value.raw);
    }
}

/// setInteractionsGeminiFunctionResponse.
fn set_response(out: &mut Vec<u8>, path: &str, value: &Res<'_>) {
    if !value.exists() {
        gj::set_raw(out, path, b"{}");
        return;
    }
    if value.kind == Kind::String {
        let text = value.bytes();
        let raw = trim_space(&text);
        if !raw.is_empty() && gj::valid(raw) {
            set_function_response_raw(out, path, raw);
            return;
        }
    }
    if !value.raw.is_empty() {
        set_function_response_result(out, path, value);
    }
}

/// The step's `call_id`, else `id`, when not blank.
pub(super) fn step_id(step: &Res<'_>) -> Vec<u8> {
    first_nonblank(&[&step.get("call_id").bytes(), &step.get("id").bytes()])
}

/// interactionsStepToGeminiParts.
fn step_to_parts(step: &Res<'_>) -> Vec<Vec<u8>> {
    match step.get("type").bytes().as_ref() {
        b"function_call" => {
            let mut part = br#"{"functionCall":{"name":"","args":{}}}"#.to_vec();
            gj::set_str(&mut part, "functionCall.name", step.get("name").bytes());
            let id = step_id(step);
            if !id.is_empty() {
                gj::set_str(&mut part, "functionCall.id", &id);
            }
            let signature = first_nonblank(&[
                &step.get("signature").bytes(),
                &step.get("thoughtSignature").bytes(),
                &step.get("thought_signature").bytes(),
            ]);
            if !signature.is_empty() {
                gj::set_str(&mut part, "thoughtSignature", &signature);
            }
            set_raw_object(
                &mut part,
                "functionCall.args",
                &first_existing(step, &["arguments", "args"]),
            );
            vec![part]
        }
        b"function_result" => {
            let mut part = br#"{"functionResponse":{"name":"","response":{}}}"#.to_vec();
            gj::set_str(&mut part, "functionResponse.name", step.get("name").bytes());
            let id = step_id(step);
            if !id.is_empty() {
                gj::set_str(&mut part, "functionResponse.id", &id);
            }
            set_response(
                &mut part,
                "functionResponse.response",
                &first_existing(step, &["result", "response"]),
            );
            vec![part]
        }
        kind => content_to_parts(&step.get("content"), kind == b"thought"),
    }
}

/// interactionsContentToGeminiParts.
fn content_to_parts(content: &Res<'_>, thought: bool) -> Vec<Vec<u8>> {
    if content.kind == Kind::String {
        return vec![text_part(&content.bytes(), thought)];
    }
    let mut parts = vec![];
    if content.is_object() {
        parts.extend(content_part_to_gemini(content, thought));
    } else if content.is_array() {
        content.each(|_, item| {
            parts.extend(content_part_to_gemini(&item, thought));
            true
        });
    }
    parts
}

/// ConvertInteractionsResponseToGeminiNonStream.
pub(crate) fn interactions_to_gemini_non_stream(ctx: &ResponseCtx<'_>, body: &[u8]) -> Result<Vec<u8>, Error> {
    let root = gj::parse(body);
    let nested = root.get("interaction");
    let interaction = if nested.exists() { nested } else { root.clone() };
    let fallback_id = format!("response_{}", now_nanos()).into_bytes();
    let state = ToGemini {
        request_model: ctx.model.as_bytes().to_vec(),
        id: first_nonblank(&[&interaction.get("id").bytes(), &root.get("id").bytes(), &fallback_id]),
        model: first_nonblank(&[
            &interaction.get("model").bytes(),
            &root.get("model").bytes(),
            ctx.model.as_bytes(),
        ]),
        service_tier: first_nonblank(&[
            &interaction.get("service_tier").bytes(),
            &root.get("service_tier").bytes(),
        ]),
        ..ToGemini::default()
    };
    let mut steps = interaction.get("steps");
    if !steps.exists() {
        steps = root.get("steps");
    }
    let mut parts = vec![];
    steps.each(|_, step| {
        parts.extend(step_to_parts(&step));
        true
    });
    Ok(state.chunk(parts, "STOP", &interactions_usage(&root), true))
}
