//! The Interactions request as a Codex Responses request.

use super::*;

struct Input {
    items: Vec<Vec<u8>>,
}

impl Input {
    fn text(&mut self, role: &str, text: &[u8]) {
        self.items.push(message(role, &text_part(role, text)));
    }

    fn content(&mut self, content: &Res<'_>, role: &str) {
        if !content.exists() {
            return;
        }
        if content.kind == Kind::String {
            self.text(role, &content.s);
        } else if content.is_array() {
            content.each(|_, part| {
                if let Some(item) = message_part(&part, role).filter(|i| !i.is_empty()) {
                    self.items.push(message(role, &item));
                }
                true
            });
        } else if content.is_object()
            && let Some(item) = message_part(content, role).filter(|i| !i.is_empty())
        {
            self.items.push(message(role, &item));
        }
    }

    fn step(&mut self, step: &Res<'_>, role: &'static str) {
        if step.kind == Kind::String {
            self.text(role, &step.s);
            return;
        }
        let steps = step.get("steps");
        if steps.is_array() {
            let role = default_role(&step.get("role").bytes(), role);
            steps.each(|_, nested| {
                self.step(&nested, role);
                true
            });
            return;
        }
        match go_lower(trim_space(&step.get("type").bytes())).as_slice() {
            b"function_call" => {
                let mut item = br#"{"type":"function_call"}"#.to_vec();
                let name = step.get("name");
                if name.exists() {
                    gj::set_str(&mut item, "name", shorten_name(&name.bytes()));
                }
                let id = call_id(step);
                if !id.is_empty() {
                    gj::set_str(&mut item, "call_id", &id);
                }
                let args = first_existing(step, &["arguments", "args"]);
                if args.exists() {
                    gj::set_str(&mut item, "arguments", json_string(&args));
                }
                self.items.push(item);
            }
            b"function_result" | b"function_call_output" => {
                let mut item = br#"{"type":"function_call_output"}"#.to_vec();
                let id = call_id(step);
                if !id.is_empty() {
                    gj::set_str(&mut item, "call_id", &id);
                }
                let output = first_existing(step, &["result", "output"]);
                if output.exists() {
                    gj::set_str(&mut item, "output", json_string(&output));
                }
                self.items.push(item);
            }
            b"model_output" | b"assistant" => self.content(&step.get("content"), "assistant"),
            b"thought" | b"reasoning" => {
                let mut text = content_text(&step.get("content"));
                if text.is_empty() {
                    text = step.get("text").bytes().into_owned();
                }
                let mut item = br#"{"type":"reasoning"}"#.to_vec();
                if !text.is_empty() {
                    gj::set_str(&mut item, "content", &text);
                }
                let id = step.get("id");
                if id.exists() {
                    gj::set_str(&mut item, "id", id.bytes());
                }
                self.items.push(item);
            }
            _ => {
                let role = default_role(&step.get("role").bytes(), role);
                let content = step.get("content");
                let text = step.get("text");
                if content.exists() {
                    self.content(&content, role);
                } else if text.exists() {
                    self.text(role, &text.bytes());
                }
            }
        }
    }
}

/// interactionsCodexReasoningEffort.
fn reasoning_effort(cfg: &Res<'_>) -> Option<Vec<u8>> {
    for path in [
        "thinking_level",
        "thinkingLevel",
        "thinking_config.thinking_level",
        "thinking_config.thinkingLevel",
        "thinkingConfig.thinking_level",
        "thinkingConfig.thinkingLevel",
        "reasoning.effort",
    ] {
        let value = cfg.get(path);
        if value.exists() {
            let effort = go_lower(trim_space(&value.bytes()));
            if !effort.is_empty() {
                return Some(effort);
            }
        }
    }
    for path in [
        "thinking_budget",
        "thinkingBudget",
        "thinking_config.thinking_budget",
        "thinking_config.thinkingBudget",
        "thinkingConfig.thinking_budget",
        "thinkingConfig.thinkingBudget",
    ] {
        let value = cfg.get(path);
        if value.exists()
            && let Some(level) = crate::thinking::convert_budget_to_level(value.int())
        {
            return Some(level.as_bytes().to_vec());
        }
    }
    None
}

/// interactionsCodexReasoningSummary.
fn reasoning_summary(cfg: &Res<'_>) -> Option<&'static str> {
    for path in ["thinking_summaries", "thinkingSummaries", "reasoning.summary"] {
        let value = cfg.get(path);
        if value.kind == Kind::String {
            match go_lower(trim_space(&value.s)).as_slice() {
                b"auto" => return Some("auto"),
                b"none" => return Some("none"),
                _ => {}
            }
        }
    }
    for path in [
        "include_thoughts",
        "includeThoughts",
        "thinking_config.include_thoughts",
        "thinking_config.includeThoughts",
        "thinkingConfig.include_thoughts",
        "thinkingConfig.includeThoughts",
    ] {
        match cfg.get(path).kind {
            Kind::True => return Some("auto"),
            Kind::False => return Some("none"),
            _ => {}
        }
    }
    None
}

/// Generation config fields copied raw (copyRawPaths).
// ponytail: Go ranges over a map here, so its output key order (and which alias wins when
// both spellings are present) varies between runs; this uses declaration order, the later
// alias winning. Goldens compare these outputs against every order Go produced.
const COPY_RAW_PATHS: [(&str, &str); 21] = [
    ("max_output_tokens", "max_output_tokens"),
    ("maxOutputTokens", "max_output_tokens"),
    ("max_tokens", "max_output_tokens"),
    ("temperature", "temperature"),
    ("top_p", "top_p"),
    ("topP", "top_p"),
    ("presence_penalty", "presence_penalty"),
    ("presencePenalty", "presence_penalty"),
    ("frequency_penalty", "frequency_penalty"),
    ("frequencyPenalty", "frequency_penalty"),
    ("parallel_tool_calls", "parallel_tool_calls"),
    ("parallelToolCalls", "parallel_tool_calls"),
    ("response_format", "response_format"),
    ("responseFormat", "response_format"),
    ("text", "text"),
    ("verbosity", "text.verbosity"),
    ("truncation", "truncation"),
    ("tool_choice", "tool_choice"),
    ("toolChoice", "tool_choice"),
    ("service_tier", "service_tier"),
    ("serviceTier", "service_tier"),
];

/// cleanedCodexToolParameters.
pub(crate) fn cleaned_parameters(params: &Res<'_>) -> Vec<u8> {
    let mut cleaned = params.raw.to_vec();
    if params.get("$schema").exists() {
        gj::delete(&mut cleaned, "$schema");
    }
    if params.get("additionalProperties").kind != Kind::False {
        gj::set_bool(&mut cleaned, "additionalProperties", false);
    }
    cleaned
}

/// codexToolFromDeclaration, as json.Marshal writes the map (sorted keys); `None` when
/// the parameters are not valid JSON (Marshal fails).
fn tool_from_declaration(declaration: &Res<'_>) -> Option<Vec<u8>> {
    let mut out = b"{".to_vec();
    let description = declaration.get("description");
    if description.exists() {
        out.extend_from_slice(b"\"description\":");
        out.extend_from_slice(&gj::quote(description.bytes()));
        out.push(b',');
    }
    out.extend_from_slice(b"\"name\":");
    out.extend_from_slice(&gj::quote(shorten_name(&declaration.get("name").bytes())));
    let params = first_existing(
        declaration,
        &["parameters", "parametersJsonSchema", "parameters_json_schema"],
    );
    if params.exists() {
        let cleaned = cleaned_parameters(&params);
        if !gj::std_valid(&cleaned) {
            return None;
        }
        out.extend_from_slice(b",\"parameters\":");
        out.extend_from_slice(&gj::compact(&cleaned, true));
    }
    out.extend_from_slice(br#","strict":false,"type":"function"}"#);
    Some(out)
}

pub(crate) fn set_raw_if_different(out: &mut Vec<u8>, path: &str, value: &Res<'_>) {
    let current = gj::get(out, path);
    if current.exists() && current.raw == value.raw {
        return;
    }
    if let Ok(updated) = gj::try_set_raw(out, path, &value.raw) {
        *out = updated;
    }
}

/// ConvertInteractionsRequestToCodex.
pub(super) fn convert(model: &str, raw: &[u8], stream: bool) -> Vec<u8> {
    let root = gj::parse(raw);
    let mut out = br#"{"model":"","instructions":"","input":[]}"#.to_vec();
    gj::set_str(&mut out, "model", model);
    if stream || root.get("stream").bool() {
        gj::set_bool(&mut out, "stream", true);
    }

    let system = first_existing(&root, &["system_instruction", "systemInstruction"]);
    if system.exists() {
        let text = system.get("text");
        let parts = system.get("parts");
        if system.kind == Kind::String {
            gj::set_str(&mut out, "instructions", &system.s);
        } else if text.kind == Kind::String {
            gj::set_str(&mut out, "instructions", &text.s);
        } else if parts.is_array() {
            let joined = content_text(&parts);
            if !joined.is_empty() {
                gj::set_str(&mut out, "instructions", &joined);
            }
        }
    }

    let cfg = first_existing(&root, &["generation_config", "generationConfig"]);
    if cfg.exists() {
        let reasoning = cfg.get("reasoning");
        if reasoning.exists() {
            gj::set_raw(&mut out, "reasoning", &reasoning.raw);
        }
        if let Some(effort) = reasoning_effort(&cfg) {
            gj::set_str(&mut out, "reasoning.effort", &effort);
        }
        if let Some(summary) = reasoning_summary(&cfg) {
            gj::set_str(&mut out, "reasoning.summary", summary);
        }
        for (source, target) in COPY_RAW_PATHS {
            let value = cfg.get(source);
            if value.exists() {
                gj::set_raw(&mut out, target, &value.raw);
            }
        }
    } else {
        let reasoning = root.get("reasoning");
        if reasoning.exists() {
            gj::set_raw(&mut out, "reasoning", &reasoning.raw);
        }
    }

    let mut input = Input { items: vec![] };
    let value = root.get("input");
    if value.kind == Kind::String {
        input.text("user", &value.s);
    } else if value.is_array() {
        value.each(|_, step| {
            input.step(&step, "user");
            true
        });
    } else if value.get("steps").is_array() {
        let role = default_role(&value.get("role").bytes(), "user");
        value.get("steps").each(|_, step| {
            input.step(&step, role);
            true
        });
    } else if value.exists() {
        input.step(&value, "user");
    }
    gj::set_items(&mut out, "input", &input.items);

    let tools = root.get("tools");
    if tools.exists() {
        if !tools.is_array() {
            gj::set_raw(&mut out, "tools", &tools.raw);
        } else {
            let mut normalized: Vec<Option<Vec<u8>>> = vec![];
            tools.each(|_, tool| {
                let declarations = first_existing(&tool, &["function_declarations", "functionDeclarations"]);
                if declarations.exists() {
                    if declarations.is_array() {
                        declarations.each(|_, d| {
                            if d.get("name").exists() {
                                normalized.push(tool_from_declaration(&d));
                            }
                            true
                        });
                    }
                } else if tool.get("name").exists() {
                    normalized.push(tool_from_declaration(&tool));
                }
                true
            });
            match normalized.into_iter().collect::<Option<Vec<_>>>() {
                Some(list) if !list.is_empty() => {
                    gj::set_raw(&mut out, "tools", gj::join(&list));
                    if !gj::get(&out, "tool_choice").exists() {
                        gj::set_str(&mut out, "tool_choice", "auto");
                    }
                }
                _ => {
                    gj::set_raw(&mut out, "tools", &tools.raw);
                }
            }
        }
    }

    let tier = root.get("service_tier");
    if tier.kind == Kind::String && matches!(go_lower(trim_space(&tier.s)).as_slice(), b"priority" | b"fast") {
        let current = gj::get(&out, "service_tier");
        if current.kind != Kind::String || current.s.as_ref() != b"priority" {
            gj::set_str(&mut out, "service_tier", "priority");
        }
    }
    let choice = root.get("tool_choice");
    if choice.exists() {
        set_raw_if_different(&mut out, "tool_choice", &choice);
    }
    for path in ["parallel_tool_calls", "store", "metadata", "include", "truncation"] {
        let value = root.get(path);
        if value.exists() {
            set_raw_if_different(&mut out, path, &value);
        }
    }
    out
}
