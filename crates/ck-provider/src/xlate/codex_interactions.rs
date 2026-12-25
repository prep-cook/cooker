//! Gemini Interactions request -> Codex (OpenAI Responses) request, and Codex events back
//! to Interactions responses (internal/translator/codex/interactions).

use crate::json::{self as gj, Kind, Res};

use crate::xlate::common::{format_rfc3339_utc, go_lower, now_nanos, now_unix, sse_event, trim_space};
use crate::xlate::stream::GoStream;
use crate::xlate::{Error, Registered, ResponseCtx};

mod request;
#[cfg(test)]
pub(crate) use request::{cleaned_parameters, set_raw_if_different};
mod request_parts;
use request::convert;
use request_parts::{
    call_id, content_text, default_role, first_existing, json_string, message, message_part, shorten_name, text_part,
};

pub static PAIR: Registered = registered!(
    Interactions -> Codex,
    request: |ctx, body| Ok(convert(ctx.model, body, ctx.stream)),
    non_stream: non_stream,
    go_stream: go_stream,
    token_count: None,
);

const NAME_LIMIT: usize = 64;

// ---------------------------------------------------------------------------------------
// Responses (interactions_codex_response.go)

/// `interaction_%d` from the current UnixNano.
fn interaction_id() -> Vec<u8> {
    format!("interaction_{}", now_nanos()).into_bytes()
}

#[derive(Default)]
struct State {
    started: bool,
    completed: bool,
    done: bool,
    step_open: bool,
    step_type: &'static str,
    step_index: i64,
    next_step: i64,
    id: Vec<u8>,
    model: Vec<u8>,
    created_at: i64,
    has_output_text: bool,
    call_name: Vec<u8>,
    call_id: Vec<u8>,
}

pub fn go_stream(ctx: &ResponseCtx<'_>) -> Box<dyn GoStream> {
    Box::new(State {
        id: interaction_id(),
        model: ctx.model.as_bytes().to_vec(),
        ..Default::default()
    })
}

/// codexItemCallID.
fn item_call_id(item: &Res<'_>) -> Vec<u8> {
    call_id(item)
}

/// codexContentText: a string `text` or `content`.
fn codex_content_text(content: &Res<'_>) -> Vec<u8> {
    for path in ["text", "content"] {
        let value = content.get(path);
        if value.kind == Kind::String {
            return value.s.to_vec();
        }
    }
    vec![]
}

fn joined(items: &Res<'_>, text_of: impl Fn(&Res<'_>) -> Vec<u8>) -> Vec<u8> {
    let mut out: Vec<u8> = vec![];
    items.each(|_, part| {
        let text = text_of(&part);
        if !text.is_empty() {
            if !out.is_empty() {
                out.push(b'\n');
            }
            out.extend_from_slice(&text);
        }
        true
    });
    out
}

/// codexReasoningText: string or array content, else the summary.
fn reasoning_text(item: &Res<'_>) -> Vec<u8> {
    let content = item.get("content");
    if content.exists() {
        if content.kind == Kind::String {
            return content.s.to_vec();
        }
        if content.is_array() {
            return joined(&content, |part| {
                let text = codex_content_text(part);
                if text.is_empty() {
                    part.get("summary_text").bytes().into_owned()
                } else {
                    text
                }
            });
        }
    }
    let summary = item.get("summary");
    if summary.kind == Kind::String {
        return summary.s.to_vec();
    }
    if summary.is_array() {
        return joined(&summary, codex_content_text);
    }
    vec![]
}

/// codexArgumentsJSON.
fn arguments_json(arguments: &Res<'_>) -> Option<Vec<u8>> {
    if !arguments.exists() {
        return None;
    }
    if arguments.kind == Kind::String {
        let parsed = gj::parse(&arguments.s);
        return Some(if parsed.exists() && parsed.is_object() {
            arguments.s.to_vec()
        } else {
            b"{}".to_vec()
        });
    }
    arguments.is_object().then(|| arguments.raw.to_vec())
}

/// mimeTypeFromCodexOutputFormat.
fn image_mime(format: &[u8]) -> Vec<u8> {
    if format.is_empty() {
        return b"image/png".to_vec();
    }
    if format.contains(&b'/') {
        return format.to_vec();
    }
    match go_lower(format).as_slice() {
        b"jpg" | b"jpeg" => b"image/jpeg".to_vec(),
        b"webp" => b"image/webp".to_vec(),
        b"gif" => b"image/gif".to_vec(),
        _ => b"image/png".to_vec(),
    }
}

/// setCodexInteractionsUsage.
fn set_usage(out: &mut Vec<u8>, path: &str, usage: &Res<'_>, stream: bool) {
    if !usage.exists() {
        return;
    }
    let or = |a: i64, b: &str| if a == 0 { usage.get(b).int() } else { a };
    let input = or(usage.get("input_tokens").int(), "prompt_tokens");
    let output = or(usage.get("output_tokens").int(), "completion_tokens");
    let mut total = usage.get("total_tokens").int();
    if total == 0 {
        total = input.wrapping_add(output);
    }
    let reasoning = or(
        usage.get("output_tokens_details.reasoning_tokens").int(),
        "reasoning_tokens",
    );
    let cached = or(usage.get("input_tokens_details.cached_tokens").int(), "cached_tokens");
    let at = |k: &str| format!("{path}.{k}");
    if stream {
        gj::set_int(out, &at("total_tokens"), total);
        gj::set_int(out, &at("total_input_tokens"), input);
        gj::set_raw(
            out,
            &at("input_tokens_by_modality"),
            format!(r#"[{{"modality":"text","tokens":{input}}}]"#),
        );
        gj::set_int(out, &at("total_cached_tokens"), cached);
        gj::set_int(out, &at("total_output_tokens"), output);
        gj::set_int(out, &at("total_tool_use_tokens"), 0);
        gj::set_int(out, &at("total_thought_tokens"), reasoning);
        return;
    }
    gj::set_int(out, &at("input_tokens"), input);
    gj::set_int(out, &at("output_tokens"), output);
    gj::set_int(out, &at("total_tokens"), total);
    if reasoning > 0 {
        gj::set_int(out, &at("reasoning_tokens"), reasoning);
    }
    if cached > 0 {
        gj::set_int(out, &at("cached_tokens"), cached);
    }
}

fn delta_event(template: &[u8], index: i64, path: &str, value: &[u8]) -> Vec<u8> {
    let mut delta = template.to_vec();
    gj::set_int(&mut delta, "index", index);
    gj::set_str(&mut delta, path, value);
    sse_event("step.delta", &delta)
}

const TEXT_DELTA: &[u8] = br#"{"index":0,"delta":{"text":"","type":"text"},"event_type":"step.delta"}"#;
const THOUGHT_DELTA: &[u8] =
    br#"{"index":0,"delta":{"content":{"text":"","type":"text"},"type":"thought_summary"},"event_type":"step.delta"}"#;
const ARGUMENTS_DELTA: &[u8] =
    br#"{"index":0,"delta":{"arguments":"","type":"arguments_delta"},"event_type":"step.delta"}"#;

impl State {
    fn created(&mut self, response: &Res<'_>, out: &mut Vec<Vec<u8>>) {
        if self.started {
            return;
        }
        let id = response.get("id").bytes();
        if !id.is_empty() {
            self.id = id.into_owned();
        }
        let model = response.get("model").bytes();
        if !model.is_empty() {
            self.model = model.into_owned();
        }
        let created_at = response.get("created_at");
        if created_at.exists() {
            self.created_at = created_at.int();
        }
        let mut created = br#"{"interaction":{"id":"","status":"in_progress","object":"interaction","model":""},"event_type":"interaction.created"}"#.to_vec();
        gj::set_str(&mut created, "interaction.id", &self.id);
        gj::set_str(&mut created, "interaction.model", &self.model);
        out.push(sse_event("interaction.created", &created));
        let mut status =
            br#"{"interaction_id":"","status":"in_progress","event_type":"interaction.status_update"}"#.to_vec();
        gj::set_str(&mut status, "interaction_id", &self.id);
        out.push(sse_event("interaction.status_update", &status));
        self.started = true;
    }

    fn completed(&mut self, response: &Res<'_>, out: &mut Vec<Vec<u8>>) {
        if self.completed {
            return;
        }
        let now = now_unix();
        let created = if self.created_at > 0 { self.created_at } else { now };
        let mut completed = br#"{"interaction":{"id":"","status":"completed","usage":{},"created":"","updated":"","service_tier":"standard","object":"interaction","model":""},"event_type":"interaction.completed"}"#.to_vec();
        gj::set_str(&mut completed, "interaction.id", &self.id);
        gj::set_str(&mut completed, "interaction.created", format_rfc3339_utc(created));
        gj::set_str(&mut completed, "interaction.updated", format_rfc3339_utc(now));
        gj::set_str(&mut completed, "interaction.model", &self.model);
        let status = response.get("status").bytes();
        if !status.is_empty() {
            gj::set_str(&mut completed, "interaction.status", &status);
        }
        set_usage(&mut completed, "interaction.usage", &response.get("usage"), true);
        out.push(sse_event("interaction.completed", &completed));
        self.completed = true;
    }

    fn finish(&mut self, out: &mut Vec<Vec<u8>>) {
        if !self.done {
            out.push(sse_event("done", b"[DONE]"));
            self.done = true;
        }
    }

    fn stop_step(&mut self, out: &mut Vec<Vec<u8>>) {
        if !self.step_open {
            return;
        }
        let mut stop = br#"{"index":0,"event_type":"step.stop"}"#.to_vec();
        gj::set_int(&mut stop, "index", self.step_index);
        out.push(sse_event("step.stop", &stop));
        self.step_open = false;
        self.step_type = "";
    }

    fn ensure_step(&mut self, kind: &'static str, item: &Res<'_>, out: &mut Vec<Vec<u8>>) {
        if self.step_open && self.step_type == kind {
            return;
        }
        self.stop_step(out);
        self.step_index = self.next_step;
        self.next_step += 1;
        self.step_open = true;
        self.step_type = kind;
        let mut start = br#"{"index":0,"step":{"type":""},"event_type":"step.start"}"#.to_vec();
        gj::set_int(&mut start, "index", self.step_index);
        gj::set_str(&mut start, "step.type", kind);
        if kind == "function_call" {
            let mut name = item.get("name").bytes().into_owned();
            if name.is_empty() {
                name = self.call_name.clone();
            }
            let mut id = item_call_id(item);
            if id.is_empty() {
                id = self.call_id.clone();
            }
            if id.is_empty() {
                id = format!("step_{}", now_nanos()).into_bytes();
            }
            gj::set_str(&mut start, "step.id", &id);
            gj::set_str(&mut start, "step.call_id", &id);
            gj::set_str(&mut start, "step.name", &name);
            gj::set_raw(&mut start, "step.arguments", b"{}");
        }
        out.push(sse_event("step.start", &start));
    }

    fn item_done(&mut self, item: &Res<'_>, out: &mut Vec<Vec<u8>>) {
        match item.get("type").bytes().as_ref() {
            b"message" => {
                if !self.has_output_text {
                    item.get("content").each(|_, content| {
                        let text = codex_content_text(&content);
                        if !text.is_empty() {
                            self.ensure_step("model_output", item, out);
                            out.push(delta_event(TEXT_DELTA, self.step_index, "delta.text", &text));
                        }
                        true
                    });
                }
            }
            b"reasoning" => {
                let text = reasoning_text(item);
                if !text.is_empty() {
                    self.ensure_step("thought", item, out);
                    out.push(delta_event(THOUGHT_DELTA, self.step_index, "delta.content.text", &text));
                }
            }
            b"function_call" | b"tool_call" => {
                self.ensure_step("function_call", item, out);
                out.push(delta_event(
                    ARGUMENTS_DELTA,
                    self.step_index,
                    "delta.arguments",
                    &item.get("arguments").bytes(),
                ));
            }
            b"image_generation_call" => {
                let result = item.get("result").bytes().into_owned();
                if !result.is_empty() {
                    self.ensure_step("model_output", item, out);
                    let mut delta = br#"{"index":0,"delta":{"content":{"type":"image","mime_type":"","data":""},"type":"content"},"event_type":"step.delta"}"#.to_vec();
                    gj::set_int(&mut delta, "index", self.step_index);
                    gj::set_str(
                        &mut delta,
                        "delta.content.mime_type",
                        image_mime(&item.get("output_format").bytes()),
                    );
                    gj::set_str(&mut delta, "delta.content.data", &result);
                    out.push(sse_event("step.delta", &delta));
                }
            }
            _ => return,
        }
        self.stop_step(out);
    }
}

impl GoStream for State {
    fn line(&mut self, line: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
        let mut payload = trim_space(line);
        if let Some(rest) = payload.strip_prefix(b"data:") {
            payload = trim_space(rest);
        }
        let mut out = vec![];
        if payload == b"[DONE]" {
            self.stop_step(&mut out);
            if !self.completed {
                self.completed(&Res::default(), &mut out);
            }
            self.finish(&mut out);
            return Ok(out);
        }
        if payload.is_empty() {
            return Ok(out);
        }
        let root = gj::parse(payload);
        let response = root.get("response");
        match root.get("type").bytes().as_ref() {
            b"response.created" => self.created(&response, &mut out),
            b"response.output_item.added" => {
                self.created(&response, &mut out);
                let item = root.get("item");
                match item.get("type").bytes().as_ref() {
                    b"message" => self.ensure_step("model_output", &item, &mut out),
                    b"reasoning" => self.ensure_step("thought", &item, &mut out),
                    b"function_call" | b"tool_call" => {
                        self.call_name = item.get("name").bytes().into_owned();
                        self.call_id = item_call_id(&item);
                        self.ensure_step("function_call", &item, &mut out);
                    }
                    _ => {}
                }
            }
            b"response.output_text.delta" => {
                self.created(&response, &mut out);
                self.ensure_step("model_output", &Res::default(), &mut out);
                out.push(delta_event(
                    TEXT_DELTA,
                    self.step_index,
                    "delta.text",
                    &root.get("delta").bytes(),
                ));
                self.has_output_text = true;
            }
            b"response.reasoning_summary_text.delta" | b"response.reasoning_text.delta" => {
                self.created(&response, &mut out);
                self.ensure_step("thought", &Res::default(), &mut out);
                out.push(delta_event(
                    THOUGHT_DELTA,
                    self.step_index,
                    "delta.content.text",
                    &root.get("delta").bytes(),
                ));
            }
            b"response.function_call_arguments.delta" => {
                self.created(&response, &mut out);
                self.ensure_step("function_call", &root.get("item"), &mut out);
                out.push(delta_event(
                    ARGUMENTS_DELTA,
                    self.step_index,
                    "delta.arguments",
                    &root.get("delta").bytes(),
                ));
            }
            b"response.output_item.done" => {
                self.created(&Res::default(), &mut out);
                self.item_done(&root.get("item"), &mut out);
            }
            b"response.completed" | b"response.incomplete" => {
                self.created(&response, &mut out);
                self.stop_step(&mut out);
                self.completed(&response, &mut out);
                self.finish(&mut out);
            }
            _ => {}
        }
        Ok(out)
    }
}

/// ConvertCodexResponseToInteractionsNonStream.
pub fn non_stream(ctx: &ResponseCtx<'_>, body: &[u8]) -> Result<Vec<u8>, Error> {
    let root = gj::parse(body);
    let mut response = root.get("response");
    if !response.exists() {
        response = root.clone();
    }
    let mut out = br#"{"id":"","object":"interaction","status":"completed","model":"","steps":[]}"#.to_vec();
    let status = response.get("status").bytes();
    if !status.is_empty() {
        gj::set_str(&mut out, "status", &status);
    }
    let mut id = response.get("id").bytes().into_owned();
    if id.is_empty() {
        id = interaction_id();
    }
    gj::set_str(&mut out, "id", &id);
    let model = response.get("model").bytes();
    if model.is_empty() {
        gj::set_str(&mut out, "model", ctx.model);
    } else {
        gj::set_str(&mut out, "model", &model);
    }
    let mut steps: Vec<Vec<u8>> = vec![];
    response.get("output").each(|_, item| {
        match item.get("type").bytes().as_ref() {
            b"message" => {
                let mut contents = vec![];
                item.get("content").each(|_, content| {
                    let text = codex_content_text(&content);
                    if !text.is_empty() {
                        let mut part = br#"{"type":"text","text":""}"#.to_vec();
                        gj::set_str(&mut part, "text", &text);
                        contents.push(part);
                    }
                    true
                });
                if !contents.is_empty() {
                    let mut step = br#"{"type":"model_output","content":[]}"#.to_vec();
                    gj::set_items(&mut step, "content", &contents);
                    steps.push(step);
                }
            }
            b"reasoning" => {
                let text = reasoning_text(&item);
                if !text.is_empty() {
                    let mut step = br#"{"type":"thought","content":[{"type":"text","text":""}]}"#.to_vec();
                    gj::set_str(&mut step, "content.0.text", &text);
                    steps.push(step);
                }
            }
            b"function_call" | b"tool_call" => {
                let mut step = br#"{"type":"function_call","name":"","arguments":{}}"#.to_vec();
                gj::set_str(&mut step, "name", item.get("name").bytes());
                let id = item_call_id(&item);
                if !id.is_empty() {
                    gj::set_str(&mut step, "call_id", &id);
                }
                if let Some(args) = arguments_json(&item.get("arguments")).filter(|a| !a.is_empty()) {
                    gj::set_raw(&mut step, "arguments", &args);
                }
                steps.push(step);
            }
            b"image_generation_call" => {
                let result = item.get("result").bytes();
                if !result.is_empty() {
                    let mut step =
                        br#"{"type":"model_output","content":[{"type":"image","mime_type":"","data":""}]}"#.to_vec();
                    gj::set_str(
                        &mut step,
                        "content.0.mime_type",
                        image_mime(&item.get("output_format").bytes()),
                    );
                    gj::set_str(&mut step, "content.0.data", &result);
                    steps.push(step);
                }
            }
            _ => {}
        }
        true
    });
    gj::set_items(&mut out, "steps", &steps);
    set_usage(&mut out, "usage", &response.get("usage"), false);
    Ok(out)
}
