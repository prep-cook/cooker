//! Gemini contents as Interactions input steps.

use super::*;

/// geminiInteractionsInputContext: the Gemini contents built from Interactions input,
/// with model turns merged and thought signatures carried to the next model part.
#[derive(Default)]
struct Input {
    pub(super) items: Vec<Vec<u8>>,
    in_model_turn: bool,
    last_step: &'static str,
    pending_signature: Vec<u8>,
    /// The consecutive user content, so that an attachment Gemini cannot carry is
    /// refused only when its whole user turn is left with nothing to send.
    run: UserRun,
    /// Set while the step being added is developer or system content.
    pub(super) instruction: bool,
}

fn signature_carrier(signature: &[u8]) -> Vec<u8> {
    let mut carrier = text_part(b"", false);
    gj::set_str(&mut carrier, "thoughtSignature", signature);
    carrier
}

fn step_signature(item: &Res<'_>) -> Vec<u8> {
    first_trimmed(&[
        &item.get("signature").bytes(),
        &item.get("thought_signature").bytes(),
        &item.get("thoughtSignature").bytes(),
    ])
}

/// interactionsGeminiContentRole.
fn content_role(role: &[u8], default_role: &str) -> &'static str {
    match go_lower(trim_space(role)).as_slice() {
        b"model" | b"assistant" => "model",
        b"user" => "user",
        _ if default_role == "model" => "model",
        _ => "user",
    }
}

impl Input {
    fn last_role_is(&self, role: &str) -> bool {
        self.items
            .last()
            .is_some_and(|c| gj::get(c, "role").bytes().as_ref() == role.as_bytes())
    }

    /// Appends to the current model turn, or opens a new model content.
    fn model_parts(&mut self, parts: Vec<Vec<u8>>, in_turn_only: bool) {
        if (!in_turn_only || self.in_model_turn) && self.last_role_is("model") {
            let last = self.items.last_mut().expect("checked");
            *last = with_parts(last, &parts, false);
        } else {
            self.items.push(content_node("model", &parts));
        }
    }

    /// flushPendingGeminiSignature.
    fn flush_signature(&mut self) {
        if self.pending_signature.is_empty() {
            return;
        }
        let carrier = signature_carrier(&std::mem::take(&mut self.pending_signature));
        self.model_parts(vec![carrier], false);
    }

    fn end_model_turn(&mut self) {
        if self.in_model_turn {
            self.flush_signature();
            self.in_model_turn = false;
        }
    }

    /// userRun: whether content added with `role` belongs to the open user turn. Model,
    /// developer and system content close it, so they never keep an emptied turn alive.
    fn tracked(&mut self, role: &str) -> bool {
        if role == "user" && !self.instruction {
            return true;
        }
        self.run.end();
        false
    }

    /// appendText: blank text does not keep a user turn alive.
    pub(super) fn text(&mut self, role: &str, text: &[u8]) {
        self.items.push(content_node(role, &[text_part(text, false)]));
        if self.tracked(role) && !trim_space(text).is_empty() {
            self.run.add();
        }
    }

    /// Records one converted (`Some`) or dropped (`None`) user part.
    fn track(&mut self, tracked: bool, part: &Res<'_>, converted: Option<&[u8]>) {
        if !tracked {
            return;
        }
        match converted {
            Some(p) if gemini_part_is_sendable(p) => self.run.add(),
            Some(_) => {}
            None => {
                let kind = interactions_attachment_type(part);
                if !kind.is_empty() {
                    self.run.drop_part(&kind);
                }
            }
        }
    }

    /// appendInteractionsContentList.
    fn content_list(&mut self, role: &str, content: &Res<'_>) {
        if !content.exists() {
            return;
        }
        let tracked = self.tracked(role);
        let mut part = |part: &Res<'_>| {
            let converted = content_part_to_gemini(part, false);
            self.track(tracked, part, converted.as_deref());
            if let Some(converted) = converted {
                self.items.push(content_node(role, &[converted]));
            }
        };
        if content.is_array() {
            content.each(|_, p| {
                part(&p);
                true
            });
        } else if content.is_object() {
            part(content);
        } else if content.kind == Kind::String {
            self.text(role, &content.bytes());
        }
    }

    /// appendInteractionsNativeContent.
    fn native_content(&mut self, item: &Res<'_>, default_role: &str) {
        let parts = item.get("parts");
        if !parts.is_array() {
            return;
        }
        let role = content_role(&item.get("role").bytes(), default_role);
        let tracked = self.tracked(role);
        let mut items = vec![];
        parts.each(|_, p| {
            let converted = native_part(&p);
            self.track(tracked, &p, converted.as_deref());
            items.extend(converted);
            true
        });
        if !items.is_empty() {
            self.items.push(content_node(role, &items));
        }
    }

    /// appendInteractionsStepToGemini.
    fn step(&mut self, item: &Res<'_>, default_role: &str) {
        let inherited = self.instruction;
        self.instruction = is_interactions_instruction_step(item, inherited);
        self.step_inner(item, default_role);
        self.instruction = inherited;
    }

    fn step_inner(&mut self, item: &Res<'_>, default_role: &str) {
        if item.kind == Kind::String {
            self.end_model_turn();
            self.text(default_role, &item.bytes());
            self.last_step = "text";
            return;
        }
        let steps = item.get("steps");
        if steps.is_array() {
            let role = match item.get("role").bytes().as_ref() {
                b"model" | b"assistant" => "model",
                b"user" => "user",
                _ => default_role,
            };
            steps.each(|_, child| {
                self.step(&child, role);
                true
            });
            return;
        }
        match item.get("type").bytes().as_ref() {
            b"model_output" => {
                self.run.end();
                if !self.pending_signature.is_empty() {
                    let carrier = signature_carrier(&std::mem::take(&mut self.pending_signature));
                    self.model_parts(vec![carrier], true);
                }
                let parts = step_content_parts(item, &["content", "text"], false);
                if !parts.is_empty() {
                    self.model_parts(parts, true);
                }
                self.in_model_turn = true;
                self.last_step = "model_output";
            }
            b"thought" => {
                self.run.end();
                let signature = step_signature(item);
                if !signature.is_empty() {
                    if !self.pending_signature.is_empty() && self.pending_signature != signature {
                        let carrier = signature_carrier(&self.pending_signature);
                        self.model_parts(vec![carrier], true);
                    }
                    self.pending_signature = signature;
                }
                let parts = step_content_parts(item, &["content", "summary", "text"], true);
                if !parts.is_empty() {
                    self.model_parts(parts, true);
                }
                self.in_model_turn = true;
                self.last_step = "thought";
            }
            b"function_call" => {
                self.run.end();
                let mut part = function_call_part(item);
                let mut signature = step_signature(item);
                if !self.pending_signature.is_empty() {
                    let pending = std::mem::take(&mut self.pending_signature);
                    if signature.is_empty() {
                        signature = pending;
                    } else if pending != signature {
                        self.model_parts(vec![signature_carrier(&pending)], true);
                    }
                }
                if !signature.is_empty() {
                    gj::set_str(&mut part, "thoughtSignature", &signature);
                }
                self.model_parts(vec![part], true);
                self.in_model_turn = true;
                self.last_step = "function_call";
            }
            b"function_result" => {
                self.end_model_turn();
                let part = function_result_part(item);
                // A tool result is content the model reads, so it keeps the user turn.
                self.run.add();
                if self.last_step == "function_result" && self.last_role_is("user") {
                    let last = self.items.last_mut().expect("checked");
                    *last = with_parts(last, &[part], true);
                } else {
                    self.items.push(content_node("user", &[part]));
                }
                self.last_step = "function_result";
            }
            b"user_input" | b"" => {
                self.end_model_turn();
                if item.get("parts").exists() {
                    self.native_content(item, default_role);
                } else {
                    self.content_list(default_role, &item.get("content"));
                }
                self.last_step = "user_input";
            }
            _ => {
                self.end_model_turn();
                let text = item.get("text");
                if item.get("parts").exists() {
                    self.native_content(item, default_role);
                } else if item.get("content").exists() {
                    self.content_list(default_role, &item.get("content"));
                } else if text.exists() {
                    self.text(default_role, &text.bytes());
                }
                self.last_step = "default";
            }
        }
    }
}

/// extractInteractionsThoughtPartsToGemini / extractInteractionsStepContentPartsToGemini:
/// the first existing field of `paths`, as Gemini parts.
fn step_content_parts(step: &Res<'_>, paths: &[&str], thought: bool) -> Vec<Vec<u8>> {
    let content = first_existing(step, paths);
    let mut parts = vec![];
    if content.is_array() {
        content.each(|_, p| {
            parts.extend(content_part_to_gemini(&p, thought));
            true
        });
    } else if content.is_object() {
        parts.extend(content_part_to_gemini(&content, thought));
    } else if content.kind == Kind::String {
        parts.push(text_part(&content.bytes(), thought));
    }
    parts
}

/// buildGeminiFunctionCallPart.
fn function_call_part(item: &Res<'_>) -> Vec<u8> {
    let mut part = br#"{"functionCall":{"name":"","args":{}}}"#.to_vec();
    gj::set_str(&mut part, "functionCall.name", item.get("name").bytes());
    let id = first_existing(item, &["call_id", "id"]);
    if id.exists() {
        gj::set_str(&mut part, "functionCall.id", id.bytes());
    }
    let args = item.get("arguments");
    if args.exists() {
        gj::set_raw(&mut part, "functionCall.args", &args.raw);
    }
    part
}

/// buildGeminiFunctionResultPart.
fn function_result_part(item: &Res<'_>) -> Vec<u8> {
    let mut part = br#"{"functionResponse":{"name":"","response":{}}}"#.to_vec();
    gj::set_str(&mut part, "functionResponse.name", item.get("name").bytes());
    let id = first_existing(item, &["call_id", "id"]);
    if id.exists() {
        gj::set_str(&mut part, "functionResponse.id", id.bytes());
    }
    let result = item.get("result");
    if result.exists() {
        set_function_response_result(&mut part, "functionResponse.response", &result);
    }
    part
}

/// appendInteractionsInput: the contents, and the refusal of a user turn left empty
/// because its only attachment has no Gemini equivalent.
pub(crate) fn input_contents(input: &Res<'_>) -> (Vec<Vec<u8>>, Result<(), crate::xlate::Error>) {
    let mut ctx = Input::default();
    if !input.exists() {
        return (ctx.items, Ok(()));
    }
    if input.kind == Kind::String {
        ctx.text("user", &input.bytes());
        return (ctx.items, Ok(()));
    }
    let steps = input.get("steps");
    if input.is_array() {
        input.each(|_, item| {
            ctx.step(&item, "user");
            true
        });
    } else if steps.is_array() {
        let role = match input.get("role").bytes().as_ref() {
            b"model" | b"assistant" => "model",
            _ => "user",
        };
        ctx.instruction = is_interactions_instruction_step(input, false);
        steps.each(|_, step| {
            ctx.step(&step, role);
            true
        });
        ctx.instruction = false;
    } else {
        ctx.step(input, "user");
    }
    ctx.flush_signature();
    ctx.run.end();
    let refused = ctx.run.result();
    (ctx.items, refused)
}
