//! Chat Completions responses as Interactions responses.

use super::*;

/// openAIToInteractionsStreamState.
#[derive(Default)]
struct ToInteractions {
    model: Vec<u8>,
    created: bool,
    status_updated: bool,
    completed: bool,
    done: bool,
    step_type: &'static str,
    step_id: Vec<u8>,
    tool_ids: HashMap<i64, Vec<u8>>,
    tool_names: HashMap<i64, Vec<u8>>,
    id: Vec<u8>,
    next_step: i64,
    step_index: i64,
    step_open: bool,
    usage: Option<Vec<u8>>,
}

pub(crate) fn openai_to_interactions_stream(ctx: &ResponseCtx<'_>) -> Box<dyn GoStream> {
    Box::new(ToInteractions {
        model: ctx.model.as_bytes().to_vec(),
        ..ToInteractions::default()
    })
}

impl ToInteractions {
    /// appendInteractionsCreated (with the status update).
    fn create(&mut self, root: &Res<'_>, out: &mut Vec<Vec<u8>>) {
        if !self.created {
            let fallback = format!("interaction_{}", now_nanos()).into_bytes();
            self.id = first_nonblank(&[&root.get("id").bytes(), &self.id, &fallback]);
            let mut created = br#"{"interaction":{"id":"","status":"in_progress","object":"interaction","model":""},"event_type":"interaction.created"}"#.to_vec();
            gj::set_str(&mut created, "interaction.id", &self.id);
            gj::set_str(
                &mut created,
                "interaction.model",
                first_nonblank(&[&self.model, &root.get("model").bytes()]),
            );
            out.push(sse_event("interaction.created", &created));
            self.created = true;
        }
        if !self.status_updated {
            let mut status =
                br#"{"interaction_id":"","status":"in_progress","event_type":"interaction.status_update"}"#.to_vec();
            gj::set_str(&mut status, "interaction_id", &self.id);
            out.push(sse_event("interaction.status_update", &status));
            self.status_updated = true;
        }
    }

    /// appendInteractionsStepStart.
    fn start_step(&mut self, kind: &'static str, step: &Res<'_>, out: &mut Vec<Vec<u8>>) {
        self.step_index = self.next_step;
        self.next_step += 1;
        self.step_type = kind;
        self.step_open = true;
        let mut start = br#"{"index":0,"step":{"type":""},"event_type":"step.start"}"#.to_vec();
        gj::set_int(&mut start, "index", self.step_index);
        gj::set_str(&mut start, "step.type", kind);
        if kind == "function_call" {
            self.step_id = first_nonblank(&[&step.get("id").bytes(), &step.get("call_id").bytes(), &self.step_id]);
            if !self.step_id.is_empty() {
                gj::set_str(&mut start, "step.id", &self.step_id);
            }
            gj::set_str(&mut start, "step.name", step.get("name").bytes());
            gj::set_raw(&mut start, "step.arguments", b"{}");
        } else {
            self.step_id.clear();
        }
        out.push(sse_event("step.start", &start));
    }

    /// appendInteractionsStepStop.
    fn stop_step(&mut self, out: &mut Vec<Vec<u8>>) {
        if !self.step_open {
            return;
        }
        let mut stop = br#"{"index":0,"event_type":"step.stop"}"#.to_vec();
        gj::set_int(&mut stop, "index", self.step_index);
        out.push(sse_event("step.stop", &stop));
        self.step_open = false;
        self.step_type = "";
        self.step_id.clear();
    }

    /// ensureInteractionsStep.
    fn ensure_step(&mut self, kind: &'static str, root: &Res<'_>, out: &mut Vec<Vec<u8>>) {
        self.create(root, out);
        if self.step_open && self.step_type == kind {
            return;
        }
        self.stop_step(out);
        self.start_step(kind, root, out);
    }

    fn delta(&self, template: &[u8], path: &str, value: &[u8], out: &mut Vec<Vec<u8>>) {
        let mut delta = template.to_vec();
        gj::set_int(&mut delta, "index", self.step_index);
        gj::set_str(&mut delta, path, value);
        out.push(sse_event("step.delta", &delta));
    }

    /// appendInteractionsCompleted.
    fn complete(&mut self, root: &Res<'_>, out: &mut Vec<Vec<u8>>) {
        if self.completed {
            return;
        }
        if !self.created {
            self.create(root, out);
        }
        let now = format_rfc3339_utc(now_unix());
        let mut completed = br#"{"interaction":{"id":"","status":"completed","usage":{},"created":"","updated":"","service_tier":"standard","object":"interaction","model":""},"event_type":"interaction.completed"}"#.to_vec();
        gj::set_str(&mut completed, "interaction.id", &self.id);
        gj::set_str(&mut completed, "interaction.created", &now);
        gj::set_str(&mut completed, "interaction.updated", &now);
        gj::set_str(
            &mut completed,
            "interaction.model",
            first_nonblank(&[&self.model, &root.get("model").bytes()]),
        );
        let usage = root.get("usage");
        if usage.exists() {
            set_interactions_usage(&mut completed, "interaction.usage", &usage);
        } else if let Some(saved) = &self.usage {
            set_interactions_usage(&mut completed, "interaction.usage", &gj::parse(saved));
        }
        out.push(sse_event("interaction.completed", &completed));
        self.completed = true;
    }

    /// appendOpenAIToolCallDelta.
    fn tool_call(&mut self, root: &Res<'_>, call: &Res<'_>, out: &mut Vec<Vec<u8>>) {
        let index = call.get("index").int();
        let id = string(&call.get("id"));
        if !id.is_empty() {
            self.tool_ids.insert(index, id);
        }
        let function = call.get("function");
        let mut name = string(&function.get("name"));
        if !name.is_empty() {
            if is_antigravity(&self.model) {
                name = antigravity_name_to_upstream(&name);
            }
            self.tool_names.insert(index, name);
        }
        let fallback = format!("call_{index}").into_bytes();
        let step_id = first_nonblank(&[&self.tool_ids.get(&index).cloned().unwrap_or_default(), &fallback]);
        if self.step_type != "function_call" || self.step_id != step_id {
            self.stop_step(out);
            let mut step = br#"{"type":"function_call","id":"","name":"","arguments":{}}"#.to_vec();
            gj::set_str(&mut step, "id", &step_id);
            gj::set_str(
                &mut step,
                "name",
                self.tool_names.get(&index).cloned().unwrap_or_default(),
            );
            self.create(root, out);
            self.start_step("function_call", &gj::parse(&step), out);
        }
        let args = function.get("arguments");
        if args.exists() && !args.bytes().is_empty() {
            self.delta(ARGUMENTS_DELTA, "delta.arguments", &args.bytes(), out);
        }
    }
}

const TEXT_DELTA: &[u8] = br#"{"index":0,"delta":{"text":"","type":"text"},"event_type":"step.delta"}"#;

const THOUGHT_DELTA: &[u8] =
    br#"{"index":0,"delta":{"content":{"text":"","type":"text"},"type":"thought_summary"},"event_type":"step.delta"}"#;

const ARGUMENTS_DELTA: &[u8] =
    br#"{"index":0,"delta":{"arguments":"","type":"arguments_delta"},"event_type":"step.delta"}"#;

impl GoStream for ToInteractions {
    /// ConvertOpenAIResponseToInteractions.
    fn line(&mut self, line: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
        let payload = sse_payload(line);
        if payload.is_empty() {
            return Ok(vec![]);
        }
        let mut out = vec![];
        if payload == b"[DONE]" {
            self.stop_step(&mut out);
            self.complete(&Res::default(), &mut out);
            if !self.done {
                out.push(sse_event("done", b"[DONE]"));
                self.done = true;
            }
            return Ok(out);
        }
        let root = gj::parse(&payload);
        if !root.exists() {
            return Ok(vec![]);
        }
        let usage = root.get("usage");
        if usage.exists() {
            self.usage = Some(usage.raw.to_vec());
        }
        let choices = root.get("choices");
        if !choices.is_array() {
            return Ok(out);
        }
        if choices.array().is_empty() {
            if usage.exists() {
                self.stop_step(&mut out);
                self.complete(&root, &mut out);
            }
            return Ok(out);
        }
        choices.each(|_, choice| {
            let delta = choice.get("delta");
            let reasoning = delta.get("reasoning_content");
            if reasoning.exists() {
                for text in reasoning_texts(&reasoning) {
                    self.ensure_step("thought", &root, &mut out);
                    self.delta(THOUGHT_DELTA, "delta.content.text", &text, &mut out);
                }
            }
            let content = delta.get("content");
            if content.exists() && !content.bytes().is_empty() {
                self.ensure_step("model_output", &root, &mut out);
                self.delta(TEXT_DELTA, "delta.text", &content.bytes(), &mut out);
            }
            let calls = delta.get("tool_calls");
            if calls.is_array() {
                calls.each(|_, call| {
                    self.tool_call(&root, &call, &mut out);
                    true
                });
            }
            if choice.get("finish_reason").exists() {
                self.stop_step(&mut out);
            }
            true
        });
        Ok(out)
    }
}

/// ConvertOpenAIResponseToInteractionsNonStream.
pub(crate) fn openai_to_interactions_non_stream(ctx: &ResponseCtx<'_>, body: &[u8]) -> Result<Vec<u8>, Error> {
    let root = gj::parse(body);
    let mut out = br#"{"id":"","status":"completed","object":"interaction","model":"","steps":[]}"#.to_vec();
    let fallback = format!("interaction_{}", now_nanos()).into_bytes();
    gj::set_str(&mut out, "id", first_nonblank(&[&root.get("id").bytes(), &fallback]));
    gj::set_str(
        &mut out,
        "model",
        first_nonblank(&[ctx.model.as_bytes(), &root.get("model").bytes()]),
    );
    let antigravity = is_antigravity(ctx.model.as_bytes());
    let mut steps = vec![];
    root.get("choices").each(|_, choice| {
        let message = choice.get("message");
        let reasoning = message.get("reasoning_content");
        if reasoning.exists() {
            for text in reasoning_texts(&reasoning) {
                steps.push(text_step("thought", &text));
            }
        }
        let content = message.get("content");
        if content.exists() && !content.bytes().is_empty() {
            steps.push(text_step("model_output", &content.bytes()));
        }
        let calls = message.get("tool_calls");
        if calls.is_array() {
            calls.each(|_, call| {
                steps.extend(tool_call_step(&call, antigravity));
                true
            });
        }
        let reason = choice.get("finish_reason");
        if reason.exists() {
            gj::set_str(&mut out, "finish_reason", reason.bytes());
        }
        true
    });
    gj::set_items(&mut out, "steps", &steps);
    set_interactions_usage(&mut out, "usage", &root.get("usage"));
    Ok(out)
}
