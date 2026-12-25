//! Consuming upstream frames.

use super::*;
use crate::devin_wire::Frame;

#[derive(Default)]
struct ToolBuilder {
    legacy: bool,
    pub(super) id: Vec<u8>,
    pub(super) name: Vec<u8>,
    pub(super) args: Vec<u8>,
}

/// What the frames read so far add up to.
#[derive(Default)]
struct Collected {
    pre_tool: Vec<u8>,
    post_tool: Vec<u8>,
    thinking: Vec<u8>,
    has_pre: bool,
    has_post: bool,
    has_thinking: bool,
    builders: Vec<ToolBuilder>,
    by_id: HashMap<Vec<u8>, usize>,
    last: Option<usize>,
    usage: Option<Usage>,
    signature: Vec<u8>,
    signature_type: Vec<u8>,
    unknown_fields: Vec<i64>,
    frames: usize,
    stop_reason: u64,
}

/// `consumeDevinFramesToInteractions`: one Interactions response from every frame.
/// Also returns the upstream usage model name (empty when none was reported).
pub(super) async fn consume_frames(
    mut reader: FrameReader,
    model: &str,
    original: &[u8],
    contract: bool,
) -> (Result<(Vec<u8>, Vec<u8>), ExecError>, Option<ResponseLog>) {
    let mut seen = Collected::default();
    let saw_eos = match seen.read(&mut reader).await {
        Ok(saw_eos) => saw_eos,
        Err((error, status)) => return (Err(error), seen.response_log(status)),
    };
    if seen
        .builders
        .iter()
        .any(|b| b.legacy && is_apply_patch_upstream_tool(original, &b.name))
    {
        return (Err(apply_patch_error()), None);
    }
    if !saw_eos {
        return (
            Err(plain_error(
                "devin upstream stream terminated prematurely before EOS trailer",
            )),
            seen.response_log("premature_eof_before_eos".into()),
        );
    }
    let response_log = seen.response_log("completed".into());
    let out = seen.response(model, contract);
    (
        Ok((out, seen.usage.map(|u| u.model_name).unwrap_or_default())),
        response_log,
    )
}

impl Collected {
    /// Reads until the trailer (true) or the end of the body (false); a failure comes with
    /// the status Go logs for it.
    async fn read(&mut self, reader: &mut FrameReader) -> Result<bool, (ExecError, String)> {
        loop {
            let (flag, payload) = match reader.next().await {
                Ok(frame) => frame,
                Err(FrameError::Eof) => return Ok(false),
                Err(FrameError::Failed(message)) => {
                    return Err((plain_error(message.clone()), format!("read_error: {message}")));
                }
            };
            self.frames += 1;
            if flag & FLAG_END_STREAM != 0 {
                if let Some((code, message)) = parse_trailer_error(&payload) {
                    let status = format!("trailer_error({code}): {message}");
                    return Err((status_error(code, message), status));
                }
                return Ok(true);
            }
            let (frame, error) = parse_frame(&payload);
            if error.is_some() {
                continue;
            }
            self.add_frame(&frame);
        }
    }

    fn add_frame(&mut self, frame: &Frame) {
        if frame.stop_reason != 0 {
            self.stop_reason = frame.stop_reason;
        }
        for field in &frame.unknown_fields {
            if !self.unknown_fields.contains(field) {
                self.unknown_fields.push(*field);
            }
        }
        merge_usage(&mut self.usage, frame.usage.as_ref(), &frame.dimension_groups);
        self.signature.extend_from_slice(&frame.signature);
        if !frame.signature_type.is_empty() {
            self.signature_type.clone_from(&frame.signature_type);
        }
        if !frame.thinking.is_empty() {
            self.thinking.extend_from_slice(&frame.thinking);
            self.has_thinking = true;
        }
        for tc in &frame.tool_calls {
            self.add_tool_call(tc);
        }
        if !frame.content.is_empty() {
            if self.builders.is_empty() {
                self.pre_tool.extend_from_slice(&frame.content);
                self.has_pre = true;
            } else {
                self.post_tool.extend_from_slice(&frame.content);
                self.has_post = true;
            }
        }
    }

    fn add_tool_call(&mut self, tc: &ToolCallDelta) {
        let chunk = if tc.arguments.is_empty() {
            &tc.invalid_json
        } else {
            &tc.arguments
        };
        let Some(index) = self.tool_builder(tc) else {
            return;
        };
        let b = &mut self.builders[index];
        if tc.arguments.is_empty() && !tc.invalid_json.is_empty() {
            b.legacy = true;
        }
        b.args.extend_from_slice(chunk);
    }

    /// The builder this delta belongs to, opened or completed; `None` once the call limit
    /// drops a new one.
    fn tool_builder(&mut self, tc: &ToolCallDelta) -> Option<usize> {
        let existing = if tc.id.is_empty() {
            self.last
        } else {
            self.by_id.get(&tc.id).copied()
        };
        let Some(index) = existing else {
            if self.builders.len() >= MAX_TOOL_CALLS {
                tracing::warn!("devin executor: total tool calls exceeded max {MAX_TOOL_CALLS}, dropping");
                return None;
            }
            self.builders.push(ToolBuilder {
                id: tc.id.clone(),
                name: tc.name.clone(),
                ..ToolBuilder::default()
            });
            let index = self.builders.len() - 1;
            if !tc.id.is_empty() {
                self.by_id.insert(tc.id.clone(), index);
            }
            self.last = Some(index);
            return Some(index);
        };
        self.last = Some(index);
        let b = &mut self.builders[index];
        if b.id.is_empty() && !tc.id.is_empty() {
            b.id.clone_from(&tc.id);
            self.by_id.insert(tc.id.clone(), index);
        }
        if !tc.name.is_empty() {
            b.name.clone_from(&tc.name);
        }
        Some(index)
    }

    /// The builders that received anything.
    fn calls(&self) -> impl Iterator<Item = &ToolBuilder> {
        self.builders
            .iter()
            .filter(|b| !(b.id.is_empty() && b.name.is_empty() && b.args.is_empty()))
    }

    /// Go's respLog for the frames read so far.
    fn response_log(&self, status: String) -> Option<ResponseLog> {
        let content = [self.pre_tool.as_slice(), self.post_tool.as_slice()].concat();
        Some(ResponseLog {
            status,
            frames: self.frames,
            content,
            thinking: self.thinking.clone(),
            signature: self.signature.clone(),
            signature_type: self.signature_type.clone(),
            tool_calls: self
                .calls()
                .map(|b| ToolCall {
                    id: b.id.clone(),
                    name: b.name.clone(),
                    arguments: b.args.clone(),
                })
                .collect(),
            usage: self.usage.clone(),
            unknown_fields: self.unknown_fields.clone(),
        })
    }

    /// The completed Interactions response.
    fn response(&self, model: &str, contract: bool) -> Vec<u8> {
        let (status, finish_reason) = completion_status(self.stop_reason);
        let mut out =
            br#"{"id":"","model":"","status":"completed","steps":[],"usage":{"total_input_tokens":0,"total_output_tokens":0,"total_cached_tokens":0}}"#.to_vec();
        gj::set_str(&mut out, "id", interaction_id());
        gj::set_str(&mut out, "model", model);
        gj::set_str(&mut out, "status", status);
        if !finish_reason.is_empty() {
            gj::set_str(&mut out, "finish_reason", finish_reason);
        }
        let steps = self.steps(contract);
        if !steps.is_empty() {
            gj::set_raw(&mut out, "steps", gj::join(&steps));
        }
        if let Some(u) = &self.usage {
            set_usage(&mut out, "usage", u);
            if contract {
                // Connect reports input and output, not a total. The codec derives the total.
                gj::delete(&mut out, "usage.total_tokens");
            }
        } else if contract {
            gj::delete(&mut out, "usage");
        }
        out
    }

    fn steps(&self, contract: bool) -> Vec<Vec<u8>> {
        let mut steps: Vec<Vec<u8>> = Vec::new();
        if self.has_thinking || !self.signature.is_empty() {
            steps.push(self.thought_step());
        }
        if self.has_pre {
            steps.push(text_step(&self.pre_tool));
        }
        for b in self.calls() {
            steps.push(call_step(b, contract));
        }
        if self.has_post {
            steps.push(text_step(&self.post_tool));
        }
        steps
    }

    fn thought_step(&self) -> Vec<u8> {
        let mut step = br#"{"type":"thought","content":[{"type":"text","text":""}]}"#.to_vec();
        if self.has_thinking {
            gj::set_str(&mut step, "content.0.text", &self.thinking);
        } else {
            gj::delete(&mut step, "content");
        }
        if !self.signature.is_empty() {
            gj::set_str(&mut step, "signature", &self.signature);
            gj::set_str(&mut step, "thought_signature", &self.signature);
        }
        step
    }
}

fn text_step(text: &[u8]) -> Vec<u8> {
    let mut step = br#"{"type":"model_output","content":[{"type":"text","text":""}]}"#.to_vec();
    gj::set_str(&mut step, "content.0.text", text);
    step
}

fn call_step(b: &ToolBuilder, contract: bool) -> Vec<u8> {
    let mut step = br#"{"type":"function_call","name":"","id":"","call_id":"","arguments":{}}"#.to_vec();
    gj::set_str(&mut step, "name", &b.name);
    gj::set_str(&mut step, "id", &b.id);
    gj::set_str(&mut step, "call_id", &b.id);
    if contract && b.legacy {
        gj::set_bool(&mut step, "invalid_json_str", true);
    }
    if !b.args.is_empty() {
        if gj::std_valid(&b.args) {
            gj::set_raw(&mut step, "arguments", &b.args);
        } else {
            gj::set_str_no_html(&mut step, "arguments", &b.args);
        }
    }
    step
}
