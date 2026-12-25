//! Responses responses as Interactions responses.

use super::*;

// ---------------------------------------------------------------------------------------
// Responses -> Interactions

/// setInteractionsUsageFromResponses.
fn set_interactions_usage(out: &mut Vec<u8>, path: &str, usage: &Res<'_>) {
    if !usage.exists() {
        return;
    }
    for (source, keys) in [
        ("input_tokens", &["input_tokens", "total_input_tokens"][..]),
        ("output_tokens", &["output_tokens", "total_output_tokens"]),
        ("total_tokens", &["total_tokens"]),
        (
            "input_tokens_details.cached_tokens",
            &["cached_tokens", "total_cached_tokens"],
        ),
        (
            "output_tokens_details.reasoning_tokens",
            &["reasoning_tokens", "total_thought_tokens"],
        ),
    ] {
        let value = usage.get(source);
        if value.exists() {
            for key in keys {
                gj::set_int(out, &format!("{path}.{key}"), value.int());
            }
        }
    }
}

/// openAIResponsesOutputItemToInteractionsStep.
fn output_item_to_step(item: &Res<'_>, antigravity: bool) -> Option<Vec<u8>> {
    match item.get("type").bytes().as_ref() {
        b"message" => {
            let mut step = br#"{"type":"model_output","content":[]}"#.to_vec();
            item.get("content").each(|_, part| {
                if let Some(converted) = content_part(&part) {
                    gj::set_raw(&mut step, "content.-1", converted);
                }
                true
            });
            Some(step)
        }
        b"function_call" => Some(function_call_step(item, antigravity, false)),
        b"reasoning" => {
            let mut step = br#"{"type":"thought","content":[]}"#.to_vec();
            item.get("summary").each(|_, summary| {
                let text = summary.get("text").bytes();
                if !text.is_empty() {
                    let mut part = br#"{"type":"text","text":""}"#.to_vec();
                    gj::set_str(&mut part, "text", &text);
                    gj::set_raw(&mut step, "content.-1", part);
                }
                true
            });
            Some(step)
        }
        _ => None,
    }
}

/// ConvertOpenAIResponsesResponseToInteractionsNonStream.
pub(crate) fn responses_to_interactions_non_stream(ctx: &ResponseCtx<'_>, body: &[u8]) -> Result<Vec<u8>, Error> {
    let root = gj::parse(body);
    let mut out = br#"{"id":"","object":"interaction","status":"completed","model":"","steps":[]}"#.to_vec();
    let status = string(&root.get("status"));
    if !status.is_empty() {
        gj::set_str(&mut out, "status", &status);
    }
    gj::set_str(&mut out, "id", root.get("id").bytes());
    gj::set_str(&mut out, "model", response_model(ctx.model, &root));
    let antigravity = is_antigravity(ctx.model.as_bytes());
    let mut steps = vec![];
    root.get("output").each(|_, item| {
        steps.extend(output_item_to_step(&item, antigravity));
        true
    });
    if !steps.is_empty() {
        gj::set_raw(&mut out, "steps", gj::join(&steps));
    }
    set_interactions_usage(&mut out, "usage", &root.get("usage"));
    Ok(out)
}

/// responsesToInteractionsStreamState. Go also records each call's step index by call
/// ID; nothing reads it back.
#[derive(Default)]
struct ToInteractions {
    model: String,
    id: Vec<u8>,
    created: bool,
    status_updated: bool,
    completed: bool,
    done: bool,
    next_step: i64,
    step_index: i64,
    step_type: &'static str,
    step_open: bool,
    sent_text: HashSet<String>,
    unkeyed_text: bool,
    args_sent: HashSet<String>,
}

pub(crate) fn responses_to_interactions_stream(ctx: &ResponseCtx<'_>) -> Box<dyn GoStream> {
    Box::new(ToInteractions {
        model: ctx.model.to_owned(),
        ..ToInteractions::default()
    })
}

const TEXT_DELTA: &[u8] = br#"{"index":0,"delta":{"text":"","type":"text"},"event_type":"step.delta"}"#;

const THOUGHT_DELTA: &[u8] =
    br#"{"index":0,"delta":{"content":{"text":"","type":"text"},"type":"thought_summary"},"event_type":"step.delta"}"#;

const ARGUMENTS_DELTA: &[u8] =
    br#"{"index":0,"delta":{"arguments":"","type":"arguments_delta"},"event_type":"step.delta"}"#;

/// openAIResponsesTextKeys.
fn text_keys(item_id: &[u8], output: Option<i64>, content: Option<i64>) -> Vec<String> {
    let Some(content) = content else {
        return vec![];
    };
    let mut keys = vec![];
    if !item_id.is_empty() {
        keys.push(format!("item:{}:content:{content}", String::from_utf8_lossy(item_id)));
    }
    if let Some(output) = output {
        keys.push(format!("output:{output}:content:{content}"));
    }
    keys.push(format!("content:{content}"));
    keys
}

/// openAIResponsesUnkeyedTextKeys.
fn unkeyed_text_keys(item_id: &[u8], output: Option<i64>) -> Vec<String> {
    let mut keys = vec![];
    if !item_id.is_empty() {
        keys.push(format!("item:{}", String::from_utf8_lossy(item_id)));
    }
    if let Some(output) = output {
        keys.push(format!("output:{output}"));
    }
    keys
}

fn optional_int(value: &Res<'_>) -> Option<i64> {
    value.exists().then(|| value.int())
}

/// textKeysFromResponsesEvent.
fn event_text_keys(root: &Res<'_>) -> Vec<String> {
    let item_id = root.get("item_id").bytes();
    let output = optional_int(&root.get("output_index"));
    match optional_int(&root.get("content_index")) {
        None => unkeyed_text_keys(&item_id, output),
        content => text_keys(&item_id, output, content),
    }
}

/// functionArgsKeysFromResponsesEvent.
fn event_args_keys(root: &Res<'_>) -> Vec<String> {
    let item = root.get("item");
    let mut keys: Vec<String> = vec![];
    for id in [
        root.get("item_id").bytes(),
        root.get("call_id").bytes(),
        item.get("call_id").bytes(),
        item.get("id").bytes(),
    ] {
        if id.is_empty() {
            continue;
        }
        let key = format!("item:{}", String::from_utf8_lossy(&id));
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    if let Some(output) = optional_int(&root.get("output_index")) {
        keys.push(format!("output:{output}"));
    }
    keys
}

impl ToInteractions {
    /// appendInteractionsCreatedDirect (with the status update).
    fn create(&mut self, response: &Res<'_>, out: &mut Vec<Vec<u8>>) {
        if self.created {
            return;
        }
        let fallback = format!("interaction_{}", now_nanos()).into_bytes();
        self.id = first_nonblank(&[&response.get("id").bytes(), &self.id, &fallback]);
        let mut created = br#"{"interaction":{"id":"","status":"in_progress","object":"interaction","model":""},"event_type":"interaction.created"}"#.to_vec();
        gj::set_str(&mut created, "interaction.id", &self.id);
        gj::set_str(&mut created, "interaction.model", response_model(&self.model, response));
        out.push(sse_event("interaction.created", &created));
        self.created = true;
        if !self.status_updated {
            let mut status =
                br#"{"interaction_id":"","status":"in_progress","event_type":"interaction.status_update"}"#.to_vec();
            gj::set_str(&mut status, "interaction_id", &self.id);
            out.push(sse_event("interaction.status_update", &status));
            self.status_updated = true;
        }
    }

    /// appendInteractionsStepStartDirect.
    fn start_step(&mut self, kind: &'static str, step: &Res<'_>, out: &mut Vec<Vec<u8>>) {
        self.step_index = self.next_step;
        self.next_step += 1;
        self.step_type = kind;
        self.step_open = true;
        let mut start = br#"{"index":0,"step":{"type":""},"event_type":"step.start"}"#.to_vec();
        gj::set_int(&mut start, "index", self.step_index);
        gj::set_str(&mut start, "step.type", kind);
        if kind == "function_call" {
            let id = first_nonblank(&[&step.get("call_id").bytes(), &step.get("id").bytes()]);
            if !id.is_empty() {
                gj::set_str(&mut start, "step.id", &id);
                gj::set_str(&mut start, "step.call_id", &id);
            }
            gj::set_str(&mut start, "step.name", step.get("name").bytes());
            gj::set_raw(&mut start, "step.arguments", b"{}");
        }
        out.push(sse_event("step.start", &start));
    }

    /// appendInteractionsStepStopDirect.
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

    /// ensureInteractionsStepDirect.
    fn ensure_step(&mut self, kind: &'static str, out: &mut Vec<Vec<u8>>) {
        self.create(&Res::default(), out);
        if self.step_open && self.step_type == kind {
            return;
        }
        self.stop_step(out);
        self.start_step(kind, &Res::default(), out);
    }

    fn delta(&self, template: &[u8], path: &str, value: &[u8], no_html: bool, out: &mut Vec<Vec<u8>>) {
        let mut delta = template.to_vec();
        gj::set_int(&mut delta, "index", self.step_index);
        if no_html {
            gj::set_str_no_html(&mut delta, path, value);
        } else {
            gj::set_str(&mut delta, path, value);
        }
        out.push(sse_event("step.delta", &delta));
    }

    fn text_delta(&self, text: &[u8], thought: bool, out: &mut Vec<Vec<u8>>) {
        if thought {
            self.delta(THOUGHT_DELTA, "delta.content.text", text, false, out);
        } else {
            self.delta(TEXT_DELTA, "delta.text", text, false, out);
        }
    }

    /// A function_call step named by the event's item (antigravity names renamed).
    fn call_step(&self, item: &Res<'_>, id: &[u8]) -> Vec<u8> {
        let mut step = br#"{"type":"function_call","name":"","arguments":{}}"#.to_vec();
        let mut name = string(&item.get("name"));
        if is_antigravity(self.model.as_bytes()) {
            name = antigravity_name_to_upstream(&name);
        }
        gj::set_str(&mut step, "name", &name);
        if !id.is_empty() {
            gj::set_str(&mut step, "id", id);
            gj::set_str(&mut step, "call_id", id);
        }
        step
    }

    /// ensureInteractionsFunctionCallStep.
    fn ensure_call_step(&mut self, root: &Res<'_>, out: &mut Vec<Vec<u8>>) {
        if self.step_open && self.step_type == "function_call" {
            return;
        }
        let mut item = root.get("item");
        if !item.exists() {
            item = root.clone();
        }
        let id = first_nonblank(&[
            &item.get("call_id").bytes(),
            &item.get("id").bytes(),
            &root.get("call_id").bytes(),
            &root.get("item_id").bytes(),
        ]);
        let step = self.call_step(&item, &id);
        self.create(&Res::default(), out);
        self.stop_step(out);
        self.start_step("function_call", &gj::parse(&step), out);
    }

    fn mark_text_sent(&mut self, keys: Vec<String>) {
        if keys.is_empty() {
            self.unkeyed_text = true;
        } else {
            self.sent_text.extend(keys);
        }
    }

    /// appendResponsesMessageFallbackToInteractions: message text not already streamed.
    fn message_fallback(&mut self, item: &Res<'_>, root: &Res<'_>, stop: bool, out: &mut Vec<Vec<u8>>) {
        let item_id = string(&item.get("id"));
        let output = optional_int(&root.get("output_index"));
        item.get("content").each(|content_index, part| {
            let kind = part.get("type").bytes();
            if kind.as_ref() != b"output_text" && kind.as_ref() != b"text" {
                return true;
            }
            let content = optional_int(&content_index);
            let keys = text_keys(&item_id, output, content);
            let unkeyed = unkeyed_text_keys(&item_id, output);
            let sent = (content.is_none() && self.unkeyed_text) || keys.iter().any(|k| self.sent_text.contains(k));
            let sent_unkeyed = if unkeyed.is_empty() {
                self.unkeyed_text
            } else {
                unkeyed.iter().any(|k| self.sent_text.contains(k))
            };
            if sent || sent_unkeyed {
                return true;
            }
            let text = part.get("text").bytes();
            if text.is_empty() {
                return true;
            }
            self.ensure_step("model_output", out);
            self.text_delta(&text, false, out);
            self.mark_text_sent(keys);
            true
        });
        if stop {
            self.stop_step(out);
        }
    }

    /// appendInteractionsCompletedDirect.
    fn complete(&mut self, response: &Res<'_>, out: &mut Vec<Vec<u8>>) {
        if self.completed {
            return;
        }
        let now = format_rfc3339_utc(now_unix());
        let mut completed = br#"{"interaction":{"id":"","status":"completed","usage":{},"created":"","updated":"","service_tier":"standard","object":"interaction","model":""},"event_type":"interaction.completed"}"#.to_vec();
        gj::set_str(&mut completed, "interaction.id", &self.id);
        gj::set_str(&mut completed, "interaction.created", &now);
        gj::set_str(&mut completed, "interaction.updated", &now);
        gj::set_str(
            &mut completed,
            "interaction.model",
            response_model(&self.model, response),
        );
        let status = string(&response.get("status"));
        if !status.is_empty() {
            gj::set_str(&mut completed, "interaction.status", &status);
        }
        set_interactions_usage(&mut completed, "interaction.usage", &response.get("usage"));
        out.push(sse_event("interaction.completed", &completed));
        self.completed = true;
    }

    fn finish(&mut self, out: &mut Vec<Vec<u8>>) {
        if !self.done {
            out.push(sse_event("done", b"[DONE]"));
            self.done = true;
        }
    }
}

impl GoStream for ToInteractions {
    /// ConvertOpenAIResponsesResponseToInteractions.
    fn line(&mut self, line: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
        let payload = sse_payload(line);
        let mut out = vec![];
        if payload.is_empty() {
            return Ok(out);
        }
        if payload == b"[DONE]" {
            self.finish(&mut out);
            return Ok(out);
        }
        let root = gj::parse(&payload);
        if !root.exists() {
            return Ok(out);
        }
        match root.get("type").bytes().as_ref() {
            b"response.created" => self.create(&root.get("response"), &mut out),
            b"response.output_text.delta" => {
                self.ensure_step("model_output", &mut out);
                self.text_delta(&root.get("delta").bytes(), false, &mut out);
                self.mark_text_sent(event_text_keys(&root));
            }
            b"response.reasoning_summary_text.delta" => {
                self.ensure_step("thought", &mut out);
                self.text_delta(&root.get("delta").bytes(), true, &mut out);
            }
            b"response.output_item.added" => {
                let item = root.get("item");
                match item.get("type").bytes().as_ref() {
                    b"function_call" => {
                        self.create(&Res::default(), &mut out);
                        self.stop_step(&mut out);
                        let id = first_nonblank(&[&item.get("call_id").bytes(), &item.get("id").bytes()]);
                        let step = self.call_step(&item, &id);
                        self.start_step("function_call", &gj::parse(&step), &mut out);
                    }
                    b"message" => self.ensure_step("model_output", &mut out),
                    b"reasoning" => self.ensure_step("thought", &mut out),
                    _ => {}
                }
            }
            b"response.function_call_arguments.delta" => {
                self.ensure_call_step(&root, &mut out);
                self.delta(
                    ARGUMENTS_DELTA,
                    "delta.arguments",
                    &root.get("delta").bytes(),
                    true,
                    &mut out,
                );
                self.args_sent.extend(event_args_keys(&root));
            }
            b"response.output_item.done" => {
                let item = root.get("item");
                match item.get("type").bytes().as_ref() {
                    b"function_call" => {
                        self.ensure_call_step(&root, &mut out);
                        let args = item.get("arguments");
                        let sent = event_args_keys(&root).iter().any(|k| self.args_sent.contains(k));
                        if args.exists() && !args.bytes().is_empty() && !sent {
                            let arguments = json_string_value(&args, b"{}");
                            self.delta(ARGUMENTS_DELTA, "delta.arguments", &arguments, true, &mut out);
                        }
                        self.stop_step(&mut out);
                    }
                    b"reasoning" => {
                        self.ensure_step("thought", &mut out);
                        item.get("summary").each(|_, summary| {
                            let text = summary.get("text").bytes();
                            if !text.is_empty() {
                                self.text_delta(&text, true, &mut out);
                            }
                            true
                        });
                        self.stop_step(&mut out);
                    }
                    b"message" => self.message_fallback(&item, &root, true, &mut out),
                    _ => {}
                }
            }
            b"response.completed" | b"response.incomplete" => {
                let response = root.get("response");
                response.get("output").each(|output_index, item| {
                    if item.get("type").bytes().as_ref() == b"message" {
                        let mut index_root = br#"{"output_index":0}"#.to_vec();
                        gj::set_int(&mut index_root, "output_index", output_index.int());
                        let id = item.get("id").bytes();
                        if !id.is_empty() {
                            gj::set_str(&mut index_root, "item_id", &id);
                        }
                        self.message_fallback(&item, &gj::parse(&index_root), false, &mut out);
                    }
                    true
                });
                self.stop_step(&mut out);
                self.complete(&response, &mut out);
                self.finish(&mut out);
            }
            _ => {}
        }
        Ok(out)
    }
}
