//! The response side.

use super::*;

// ---------------------------------------------------------------------------------------
// Responses

const USAGE_KEYS: [&str; 5] = [
    "input_tokens",
    "output_tokens",
    "cache_read_input_tokens",
    "cache_creation_input_tokens",
    "thinking_tokens",
];

/// claudeToInteractionsStreamState (also the accumulator of the SSE non-stream path).
#[derive(Default)]
struct State {
    request_model: Vec<u8>,
    id: Vec<u8>,
    pub(super) model: Vec<u8>,
    created: bool,
    status_updated: bool,
    completed: bool,
    done: bool,
    usage: Vec<u8>,
    step_index: i64,
    active_index: i64,
    active_open: bool,
    current: HashMap<i64, &'static str>,
    names: HashMap<i64, Vec<u8>>,
    ids: HashMap<i64, Vec<u8>>,
    args: HashMap<i64, Vec<u8>>,
}

pub(super) fn go_stream(ctx: &ResponseCtx<'_>) -> Box<dyn GoStream> {
    Box::new(State {
        request_model: ctx.model.as_bytes().to_vec(),
        model: ctx.model.as_bytes().to_vec(),
        ..State::default()
    })
}

/// claudeBlockInteractionsStepType.
fn block_step_type(kind: &[u8]) -> &'static str {
    match kind {
        b"thinking" => "thought",
        b"tool_use" => "function_call",
        _ => "model_output",
    }
}

/// claudeDeltaInteractionsStepType.
fn delta_step_type(kind: &[u8]) -> &'static str {
    match kind {
        b"thinking_delta" => "thought",
        b"input_json_delta" => "function_call",
        _ => "model_output",
    }
}

/// A step object for step.start: its type, plus a function call's name and IDs.
fn step_json(kind: &str, name: &[u8], id: &[u8]) -> Vec<u8> {
    let mut step = br#"{"type":""}"#.to_vec();
    gj::set_str(&mut step, "type", kind);
    if kind == "function_call" {
        gj::set_str(&mut step, "name", name);
        if !id.is_empty() {
            gj::set_str(&mut step, "id", id);
            gj::set_str(&mut step, "call_id", id);
        }
        gj::set_raw(&mut step, "arguments", b"{}");
    }
    step
}

/// claudeToolUseToInteractionsStep.
fn tool_use_step(part: &Res<'_>, args: &[u8]) -> Vec<u8> {
    let mut step = br#"{"type":"function_call","name":"","arguments":{}}"#.to_vec();
    gj::set_str(&mut step, "name", part.get("name").bytes());
    let id = part.get("id").bytes();
    if !id.is_empty() {
        gj::set_str(&mut step, "id", &id);
        gj::set_str(&mut step, "call_id", &id);
    }
    if !args.is_empty() && gj::valid(args) {
        gj::set_raw(&mut step, "arguments", args);
    }
    step
}

/// A model_output or thought step with one text item.
fn text_step(kind: &str, text: &[u8]) -> Vec<u8> {
    let mut step = br#"{"type":"","content":[]}"#.to_vec();
    gj::set_str(&mut step, "type", kind);
    let mut item = br#"{"type":"text","text":""}"#.to_vec();
    gj::set_str(&mut item, "text", text);
    gj::set_items(&mut step, "content", &[item]);
    step
}

/// setInteractionsUsageFromClaude.
fn set_usage(out: &mut Vec<u8>, path: &str, usage: &Res<'_>) {
    if !usage.exists() {
        return;
    }
    let input = usage.get("input_tokens");
    let output = usage.get("output_tokens");
    let cache_read = usage.get("cache_read_input_tokens").int();
    let cache_creation = usage.get("cache_creation_input_tokens").int();
    let thinking = usage.get("thinking_tokens").int();
    let set = |out: &mut Vec<u8>, key: &str, value: i64| gj::set_int(out, &format!("{path}.{key}"), value);
    if input.exists() {
        set(out, "input_tokens", input.int());
        set(out, "total_input_tokens", input.int());
    }
    if output.exists() {
        set(out, "output_tokens", output.int());
        set(out, "total_output_tokens", output.int());
    }
    if input.exists() || output.exists() {
        set(out, "total_tokens", input.int().wrapping_add(output.int()));
    }
    if cache_read != 0 || cache_creation != 0 {
        let cached = cache_read.wrapping_add(cache_creation);
        set(out, "cached_tokens", cached);
        set(out, "total_cached_tokens", cached);
    }
    if thinking != 0 {
        set(out, "reasoning_tokens", thinking);
        set(out, "total_thought_tokens", thinking);
    }
}

impl State {
    /// mergeClaudeUsage.
    fn merge_usage(&mut self, usage: &Res<'_>) {
        if !usage.exists() {
            return;
        }
        if self.usage.is_empty() {
            self.usage = b"{}".to_vec();
        }
        for key in USAGE_KEYS {
            let value = usage.get(key);
            if value.exists() {
                gj::set_raw(&mut self.usage, key, &value.raw);
            }
        }
    }

    fn forget(&mut self, index: i64) {
        self.current.remove(&index);
        self.names.remove(&index);
        self.ids.remove(&index);
        self.args.remove(&index);
    }

    /// appendClaudeInteractionsCreated (with the status update).
    fn create(&mut self, model: &[u8], out: &mut Vec<Vec<u8>>) {
        if self.created {
            return;
        }
        let fallback = format!("interaction_{}", now_nanos()).into_bytes();
        self.id = first_nonempty(&[&self.id, &fallback]);
        let mut created = br#"{"interaction":{"id":"","status":"in_progress","object":"interaction","model":""},"event_type":"interaction.created"}"#.to_vec();
        gj::set_str(&mut created, "interaction.id", &self.id);
        gj::set_str(&mut created, "interaction.model", first_nonempty(&[&self.model, model]));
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

    /// appendClaudeInteractionsStepStart: the step index advances on stop.
    fn start_step(&mut self, step: &[u8], out: &mut Vec<Vec<u8>>) {
        self.active_index = self.step_index;
        self.active_open = true;
        let mut start = br#"{"index":0,"step":{"type":""},"event_type":"step.start"}"#.to_vec();
        gj::set_int(&mut start, "index", self.active_index);
        gj::set_raw(&mut start, "step", step);
        out.push(sse_event("step.start", &start));
    }

    /// appendClaudeInteractionsStepStop.
    fn stop_step(&mut self, out: &mut Vec<Vec<u8>>) {
        if !self.active_open {
            return;
        }
        let mut stop = br#"{"index":0,"event_type":"step.stop"}"#.to_vec();
        gj::set_int(&mut stop, "index", self.active_index);
        out.push(sse_event("step.stop", &stop));
        self.active_open = false;
        self.step_index += 1;
    }

    /// appendClaudeDeltaToInteractions.
    fn delta(&mut self, delta: &Res<'_>, index: i64, out: &mut Vec<Vec<u8>>) {
        let mut payload = br#"{"index":0,"delta":{"text":"","type":"text"},"event_type":"step.delta"}"#.to_vec();
        gj::set_int(&mut payload, "index", self.active_index);
        match delta.get("type").bytes().as_ref() {
            b"text_delta" => {
                gj::set_str(&mut payload, "delta.text", delta.get("text").bytes());
            }
            b"thinking_delta" => {
                gj::set_str(&mut payload, "delta.type", "thought_summary");
                gj::set_str(&mut payload, "delta.content.type", "text");
                gj::set_str(&mut payload, "delta.content.text", delta.get("thinking").bytes());
                gj::delete(&mut payload, "delta.text");
            }
            b"input_json_delta" => {
                let partial = string(&delta.get("partial_json"));
                self.args.entry(index).or_default().extend_from_slice(&partial);
                payload = br#"{"index":0,"delta":{"arguments":"","type":"arguments_delta"},"event_type":"step.delta"}"#
                    .to_vec();
                gj::set_int(&mut payload, "index", self.active_index);
                gj::set_str(&mut payload, "delta.arguments", &partial);
            }
            _ => return,
        }
        out.push(sse_event("step.delta", &payload));
    }

    /// appendClaudeInteractionsCompleted.
    fn complete(&mut self, model: &[u8], root: &Res<'_>, out: &mut Vec<Vec<u8>>) {
        if self.completed {
            return;
        }
        self.create(model, out);
        let now = format_rfc3339_utc(now_unix());
        let mut completed = br#"{"interaction":{"id":"","status":"completed","usage":{},"created":"","updated":"","service_tier":"standard","object":"interaction","model":""},"event_type":"interaction.completed"}"#.to_vec();
        gj::set_str(&mut completed, "interaction.id", &self.id);
        gj::set_str(&mut completed, "interaction.created", &now);
        gj::set_str(&mut completed, "interaction.updated", &now);
        gj::set_str(
            &mut completed,
            "interaction.model",
            first_nonempty(&[&self.model, model]),
        );
        if self.usage.is_empty() {
            set_usage(&mut completed, "interaction.usage", &root.get("usage"));
        } else {
            set_usage(&mut completed, "interaction.usage", &gj::parse(&self.usage));
        }
        out.push(sse_event("interaction.completed", &completed));
        self.completed = true;
    }
}

/// claudeInteractionsSSEPayload: only `data:` lines (and a bare `[DONE]`) carry events.
fn sse_payload(raw: &[u8]) -> &[u8] {
    let trimmed = trim_space(raw);
    if trimmed == b"[DONE]" {
        return trimmed;
    }
    trimmed.strip_prefix(b"data:").map(trim_space).unwrap_or_default()
}

impl GoStream for State {
    /// ConvertClaudeResponseToInteractions.
    fn line(&mut self, line: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
        let payload = sse_payload(line);
        let mut out = vec![];
        if payload.is_empty() {
            return Ok(out);
        }
        if payload == b"[DONE]" {
            if !self.done {
                out.push(sse_event("done", b"[DONE]"));
                self.done = true;
            }
            return Ok(out);
        }
        let model = self.request_model.clone();
        let root = gj::parse(payload);
        match root.get("type").bytes().as_ref() {
            b"message_start" => {
                let message = root.get("message");
                let fallback = format!("interaction_{}", now_nanos()).into_bytes();
                self.id = first_nonempty(&[&message.get("id").bytes(), &self.id, &fallback]);
                self.model = first_nonempty(&[&message.get("model").bytes(), &self.model, &model]);
                self.merge_usage(&message.get("usage"));
                let current = self.model.clone();
                self.create(&current, &mut out);
            }
            b"content_block_start" => {
                self.create(&model, &mut out);
                self.stop_step(&mut out);
                let index = root.get("index").int();
                let block = root.get("content_block");
                let kind = block_step_type(&block.get("type").bytes());
                self.current.insert(index, kind);
                if kind == "function_call" {
                    let name = string(&block.get("name"));
                    if !name.is_empty() {
                        self.names.insert(index, name);
                    }
                    let id = string(&block.get("id"));
                    if !id.is_empty() {
                        self.ids.insert(index, id);
                    }
                    let input = block.get("input");
                    if input.is_object() && &input.raw[..] != b"{}" {
                        self.args.insert(index, input.raw.to_vec());
                    }
                }
                let step = step_json(kind, &block.get("name").bytes(), &block.get("id").bytes());
                self.start_step(&step, &mut out);
            }
            b"content_block_delta" => {
                let index = root.get("index").int();
                let delta = root.get("delta");
                match self.current.get(&index).copied() {
                    None => {
                        let kind = delta_step_type(&delta.get("type").bytes());
                        self.create(&model, &mut out);
                        self.stop_step(&mut out);
                        self.start_step(format!(r#"{{"type":"{kind}"}}"#).as_bytes(), &mut out);
                        self.current.insert(index, kind);
                    }
                    Some(kind) if !self.active_open || self.active_index != index => {
                        self.create(&model, &mut out);
                        self.stop_step(&mut out);
                        let name = self.names.get(&index).cloned().unwrap_or_default();
                        let id = self.ids.get(&index).cloned().unwrap_or_default();
                        self.start_step(&step_json(kind, &name, &id), &mut out);
                    }
                    Some(_) => {}
                }
                self.delta(&delta, index, &mut out);
            }
            b"content_block_stop" => {
                self.stop_step(&mut out);
                self.forget(root.get("index").int());
            }
            b"message_delta" => {
                self.merge_usage(&root.get("usage"));
                self.stop_step(&mut out);
                self.complete(&model, &root, &mut out);
            }
            b"message_stop" => self.complete(&model, &root, &mut out),
            b"error" => {
                self.create(&model, &mut out);
                self.complete(&model, &root, &mut out);
            }
            _ => {}
        }
        Ok(out)
    }
}

/// ConvertClaudeResponseToInteractionsNonStream: a Claude message, or a buffered stream.
pub(super) fn non_stream(ctx: &ResponseCtx<'_>, body: &[u8]) -> Result<Vec<u8>, Error> {
    let root = gj::parse(body);
    let mut out = br#"{"id":"","object":"interaction","status":"completed","model":"","steps":[]}"#.to_vec();
    let fallback = format!("interaction_{}", now_nanos()).into_bytes();
    let mut steps = vec![];
    if root.exists() && root.get("content").exists() {
        gj::set_str(&mut out, "id", first_nonempty(&[&root.get("id").bytes(), &fallback]));
        gj::set_str(
            &mut out,
            "model",
            first_nonempty(&[&root.get("model").bytes(), ctx.model.as_bytes()]),
        );
        root.get("content").each(|_, part| {
            match part.get("type").bytes().as_ref() {
                b"text" => steps.push(text_step("model_output", &part.get("text").bytes())),
                b"thinking" => steps.push(text_step("thought", &part.get("thinking").bytes())),
                b"tool_use" => steps.push(tool_use_step(&part, trim_space(&part.get("input").raw))),
                _ => {}
            }
            true
        });
        if !steps.is_empty() {
            gj::set_raw(&mut out, "steps", gj::join(&steps));
        }
        set_usage(&mut out, "usage", &root.get("usage"));
        return Ok(out);
    }
    gj::set_str(&mut out, "id", &fallback);
    gj::set_str(&mut out, "model", ctx.model);
    let mut st = State::default();
    for line in body.split(|&c| c == b'\n') {
        let Some(payload) = trim_space(line).strip_prefix(b"data:") else {
            continue;
        };
        let payload = trim_space(payload);
        if payload == b"[DONE]" {
            continue;
        }
        let event = gj::parse(payload);
        let index = event.get("index").int();
        match event.get("type").bytes().as_ref() {
            b"message_start" => {
                let message = event.get("message");
                let id = message.get("id").bytes();
                if !id.is_empty() {
                    gj::set_str(&mut out, "id", &id);
                }
                let model = message.get("model").bytes();
                if !model.is_empty() {
                    gj::set_str(&mut out, "model", &model);
                }
                st.merge_usage(&message.get("usage"));
            }
            b"content_block_start" => {
                let block = event.get("content_block");
                let kind = block.get("type").bytes();
                st.current.insert(index, block_step_type(&kind));
                if kind.as_ref() == b"tool_use" {
                    st.names.insert(index, string(&block.get("name")));
                    st.ids.insert(index, string(&block.get("id")));
                    let input = block.get("input");
                    if input.is_object() && &input.raw[..] != b"{}" {
                        st.args.insert(index, input.raw.to_vec());
                    }
                }
            }
            b"content_block_delta" => {
                let delta = event.get("delta");
                let text = match delta.get("type").bytes().as_ref() {
                    b"text_delta" => Some(delta.get("text")),
                    b"thinking_delta" => Some(delta.get("thinking")),
                    b"input_json_delta" => Some(delta.get("partial_json")),
                    _ => None,
                };
                if let Some(text) = text {
                    st.args.entry(index).or_default().extend_from_slice(&text.bytes());
                }
            }
            b"content_block_stop" => {
                let text = st.args.get(&index).cloned().unwrap_or_default();
                let step = match st.current.get(&index).copied() {
                    Some("thought") => text_step("thought", &text),
                    Some("function_call") => {
                        let mut part = br#"{"type":"tool_use","id":"","name":"","input":{}}"#.to_vec();
                        gj::set_str(&mut part, "id", st.ids.get(&index).cloned().unwrap_or_default());
                        gj::set_str(&mut part, "name", st.names.get(&index).cloned().unwrap_or_default());
                        tool_use_step(&gj::parse(&part), trim_space(&text))
                    }
                    _ => text_step("model_output", &text),
                };
                st.forget(index);
                steps.push(step);
            }
            b"message_delta" => st.merge_usage(&event.get("usage")),
            _ => {}
        }
    }
    if !steps.is_empty() {
        gj::set_raw(&mut out, "steps", gj::join(&steps));
    }
    if !st.usage.is_empty() {
        set_usage(&mut out, "usage", &gj::parse(&st.usage));
    }
    Ok(out)
}
