//! Gemini client, Antigravity upstream (internal/translator/antigravity/gemini):
//! ConvertGeminiRequestToAntigravity, ConvertAntigravityResponseToGemini, its NonStream
//! and GeminiTokenCount. The OpenAI Chat and Responses Antigravity translators reuse the
//! request envelope.

use std::collections::{HashMap, HashSet};

use crate::format::Format;
use crate::json::{self as gj, Kind, Res};
use crate::signature::sanitize_gemini_request_thought_signatures;
use crate::xlate::antigravity_support::gemini_gemini::{attach_default_safety_settings, has_function_response};
use crate::xlate::common::{go_lower, restore_sanitized_tool_name, trim_space};
use crate::xlate::responses_tools::{
    disambiguated_tool_name_map, map_sanitized_function_name, sanitized_function_name_map,
};
use crate::xlate::stream::GoStream;
use crate::xlate::{Error, Registered, RequestCtx, ResponseCtx};

pub(crate) use crate::xlate::antigravity_gemini_contents::{fix_cli_tool_response, sanitize_claude_signatures};

pub static PAIR: Registered = registered!(
    request: |ctx, body| Ok(convert(ctx.model, body)),
    non_stream: |ctx, body| Ok(non_stream(ctx.original_request, body)),
    go_stream: go_stream,
    token_count: Some(crate::xlate::antigravity_support::gemini_gemini::token_count),
);

/// The part fields that can carry a function name.
pub(crate) const NAME_FIELDS: [&str; 4] = ["functionCall", "functionResponse", "function_call", "function_response"];

// ---------------------------------------------------------------------------------------
// Request

/// ConvertGeminiRequestToAntigravity: wraps the Gemini request in the Antigravity
/// envelope, groups function responses with their calls, normalizes roles, schemas and
/// tool declarations, maps function names to Gemini-safe names and sanitizes thought
/// signatures. A request without `contents` becomes an empty body.
pub(crate) fn convert(model: &str, input: &[u8]) -> Vec<u8> {
    envelope(model, input, false)
}

/// The translation of a token count, which takes a fragment of a conversation: a function
/// response without its call stays in the contents.
pub(crate) fn translate_count(ctx: &RequestCtx<'_>, body: &[u8]) -> Result<Vec<u8>, Error> {
    let wrapped = gj::get(body, crate::gemini_exec::COUNT_WRAPPER);
    let body = if wrapped.exists() { wrapped.raw() } else { body };
    super::translate_registered(Format::Gemini, Format::Antigravity, ctx, body, |body| {
        Ok(envelope(ctx.model, body, true))
    })
}

fn envelope(model: &str, input: &[u8], count: bool) -> Vec<u8> {
    let names = sanitized_function_name_map(input);
    let mut raw = br#"{"project":"","request":{},"model":""}"#.to_vec();
    gj::set_str(&mut raw, "model", model);
    gj::set_raw(&mut raw, "request", input);
    if gj::get(&raw, "request.model").exists() {
        gj::delete(&mut raw, "request.model");
    }
    let Some(mut raw) = fix_cli_tool_response(&raw, count) else {
        return vec![];
    };

    let system = gj::get(&raw, "request.system_instruction").into_owned();
    if system.exists() {
        gj::set_raw(&mut raw, "request.systemInstruction", &system.raw);
        gj::delete(&mut raw, "request.system_instruction");
    }
    normalize_response_schema(&mut raw);
    normalize_roles(&mut raw);

    let tools = gj::get(&raw, "request.tools").into_owned();
    if tools.is_array() {
        normalize_tools(&mut raw, &tools, &names);
        remove_empty_function_tools(&mut raw);
    }
    rewrite_function_names(
        &mut raw,
        &names,
        "request.contents",
        &NAME_FIELDS,
        &[
            "request.toolConfig.functionCallingConfig.allowedFunctionNames",
            "request.tool_config.function_calling_config.allowed_function_names",
        ],
    );

    let raw = if go_lower(model.as_bytes()).windows(6).any(|w| w == b"claude") {
        sanitize_claude_signatures(raw)
    } else {
        sanitize_gemini_request_thought_signatures(&raw, "request.contents")
    };
    attach_default_safety_settings(raw, "request.safetySettings")
}

/// normalizeGeminiGenerationConfigResponseSchema: `responseJsonSchema` (either spelling)
/// becomes `responseSchema` unless one is already set.
fn normalize_response_schema(raw: &mut Vec<u8>) {
    for container in ["request.generationConfig", "request.generation_config"] {
        if !gj::get(raw, container).exists() {
            continue;
        }
        for key in ["responseJsonSchema", "response_json_schema"] {
            let old = format!("{container}.{key}");
            let schema = gj::get(raw, &old).into_owned();
            if schema.exists() {
                let target = format!("{container}.responseSchema");
                if !gj::get(raw, &target).exists() {
                    gj::set_raw(raw, &target, &schema.raw);
                }
                gj::delete(raw, &old);
            }
        }
    }
}

/// Missing or invalid content roles: function responses are user turns, anything else
/// alternates from the previous role. The array is only rebuilt when a role changes.
fn normalize_roles(raw: &mut Vec<u8>) {
    let contents = gj::get(raw, "request.contents").into_owned();
    if !contents.is_array() {
        return;
    }
    let valid = |c: &Res<'_>| matches!(c.get("role").bytes().as_ref(), b"user" | b"model");
    let mut needed = false;
    contents.each(|_, c| {
        needed = !valid(&c);
        !needed
    });
    if !needed {
        return;
    }
    let mut items = vec![];
    let mut previous: Vec<u8> = vec![];
    contents.each(|_, value| {
        let mut content = value.raw.to_vec();
        let role = if valid(&value) {
            value.get("role").bytes().into_owned()
        } else {
            let role: &[u8] = if has_function_response(&value.raw) || previous.is_empty() || previous == b"model" {
                b"user"
            } else {
                b"model"
            };
            gj::set_str(&mut content, "role", role);
            role.to_vec()
        };
        previous = role;
        items.push(content);
        true
    });
    gj::set_raw(raw, "request.contents", gj::join(&items));
}

/// Declarations get their request-specific names (duplicates after mapping are dropped,
/// non-string names become strings) and `parameters` moves to `parametersJsonSchema`.
fn normalize_tools(raw: &mut Vec<u8>, tools: &Res<'_>, names: &HashMap<Vec<u8>, Vec<u8>>) {
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    let mut tools_changed = false;
    let mut items = vec![];
    tools.each(|_, tool| {
        let mut tool_json = tool.raw.to_vec();
        for key in ["functionDeclarations", "function_declarations"] {
            let declarations = tool.get(key);
            if !declarations.is_array() {
                continue;
            }
            let mut changed = false;
            let mut kept = vec![];
            declarations.each(|_, declaration| {
                let name = declaration.get("name");
                let original = name.bytes();
                let mapped = map_sanitized_function_name(names, &original);
                if !mapped.is_empty() && !seen.insert(mapped.clone()) {
                    changed = true;
                    return true;
                }
                let mut out = declaration.raw.to_vec();
                if name.kind != Kind::String || mapped != *original {
                    gj::set_str(&mut out, "name", &mapped);
                    changed = true;
                }
                let parameters = declaration.get("parameters");
                if parameters.exists() {
                    gj::set_raw(&mut out, "parametersJsonSchema", &parameters.raw);
                    gj::delete(&mut out, "parameters");
                    changed = true;
                }
                kept.push(out);
                true
            });
            if changed && gj::set_raw(&mut tool_json, key, gj::join(&kept)) {
                tools_changed = true;
            }
        }
        items.push(tool_json);
        true
    });
    if tools_changed {
        gj::set_raw(raw, "request.tools", gj::join(&items));
    }
}

/// removeEmptyGeminiFunctionTools: empty declaration lists, then tools left empty, then
/// an empty `tools` array are removed.
pub(crate) fn remove_empty_function_tools(raw: &mut Vec<u8>) {
    let tools = gj::get(raw, "request.tools").into_owned();
    if tools.is_array() && tools.array().is_empty() {
        gj::delete(raw, "request.tools");
        return;
    }
    let mut changed = false;
    let mut cleaned = vec![];
    for tool in tools.array() {
        let mut tool_json = tool.raw.to_vec();
        if tool.is_object() {
            for key in ["functionDeclarations", "function_declarations"] {
                let declarations = tool.get(key);
                if declarations.is_array() && declarations.array().is_empty() {
                    gj::delete(&mut tool_json, key);
                    changed = true;
                }
            }
            if gj::parse(&tool_json).map().is_empty() {
                changed = true;
                continue;
            }
        }
        cleaned.push(tool_json);
    }
    if !changed {
        return;
    }
    if cleaned.is_empty() {
        gj::delete(raw, "request.tools");
    } else {
        gj::set_raw(raw, "request.tools", gj::join(&cleaned));
    }
}

/// The mapped name for a part's function-name field, when it must be rewritten.
fn renamed(part: &Res<'_>, field: &str, names: &HashMap<Vec<u8>, Vec<u8>>) -> Option<Vec<u8>> {
    let name = part.get(&format!("{field}.name"));
    let current = name.bytes();
    if current.is_empty() {
        return None;
    }
    let mapped = map_sanitized_function_name(names, &current);
    (name.kind != Kind::String || mapped != *current).then_some(mapped)
}

/// rewriteGeminiFunctionNames: function names in `fields` of the contents' parts and the
/// allowed function names become their request-specific Gemini-safe names.
pub(crate) fn rewrite_function_names(
    raw: &mut Vec<u8>,
    names: &HashMap<Vec<u8>, Vec<u8>>,
    contents_path: &str,
    fields: &[&str],
    allowed_paths: &[&str],
) {
    let contents = gj::get(raw, contents_path).into_owned();
    let mut can_batch = contents.is_array();
    if can_batch {
        contents.each(|_, content| {
            let parts = content.get("parts");
            can_batch = !(parts.exists() && !parts.is_array());
            can_batch
        });
    }
    if can_batch {
        let mut needed = false;
        contents.each(|_, content| {
            content.get("parts").each(|_, part| {
                needed = fields.iter().any(|f| renamed(&part, f, names).is_some());
                !needed
            });
            !needed
        });
        if needed {
            let mut items = vec![];
            contents.each(|_, content| {
                let mut content_json = content.raw.to_vec();
                let mut changed = false;
                let mut parts = vec![];
                content.get("parts").each(|_, part| {
                    let mut part_json = part.raw.to_vec();
                    for field in fields {
                        if let Some(mapped) = renamed(&part, field, names) {
                            gj::set_str(&mut part_json, &format!("{field}.name"), &mapped);
                            changed = true;
                        }
                    }
                    parts.push(part_json);
                    true
                });
                if changed {
                    gj::set_raw(&mut content_json, "parts", gj::join(&parts));
                }
                items.push(content_json);
                true
            });
            gj::set_raw(raw, contents_path, gj::join(&items));
        }
    } else {
        for (ci, content) in contents.array().iter().enumerate() {
            for (pi, part) in content.get("parts").array().iter().enumerate() {
                for field in fields {
                    if let Some(mapped) = renamed(part, field, names) {
                        gj::set_str(raw, &format!("{contents_path}.{ci}.parts.{pi}.{field}.name"), &mapped);
                    }
                }
            }
        }
    }

    for &path in allowed_paths {
        let allowed = gj::get(raw, path).into_owned();
        if allowed.is_array() {
            let mut changed = false;
            let mut items = vec![];
            allowed.each(|_, name| {
                let current = name.bytes();
                let mapped = map_sanitized_function_name(names, &current);
                changed |= name.kind != Kind::String || mapped != *current;
                items.push(gj::quote(&mapped));
                true
            });
            if changed {
                gj::set_raw(raw, path, gj::join(&items));
            }
        } else {
            for (i, name) in allowed.array().iter().enumerate() {
                let current = name.bytes();
                let mapped = map_sanitized_function_name(names, &current);
                if name.kind == Kind::String && mapped == *current {
                    continue;
                }
                gj::set_str(raw, &format!("{path}.{i}"), &mapped);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------
// Responses

/// restoreUsageMetadata: the executor's `cpaUsageMetadata` back to `usageMetadata`.
pub(crate) fn restore_usage(mut chunk: Vec<u8>) -> Vec<u8> {
    let usage = gj::get(&chunk, "cpaUsageMetadata").into_owned();
    if usage.exists() {
        gj::set_raw(&mut chunk, "usageMetadata", &usage.raw);
        gj::delete(&mut chunk, "cpaUsageMetadata");
    }
    chunk
}

/// restoreGeminiFunctionNames: sanitized function names in `fields` of every candidate
/// part back to the declared names.
pub(crate) fn restore_names(mut chunk: Vec<u8>, map: &HashMap<Vec<u8>, Vec<u8>>, fields: &[&str]) -> Vec<u8> {
    if map.is_empty() {
        return chunk;
    }
    let candidates = gj::get(&chunk, "candidates").into_owned();
    for (ci, candidate) in candidates.array().iter().enumerate() {
        for (pi, part) in candidate.get("content.parts").array().iter().enumerate() {
            for field in fields {
                let name = part.get(&format!("{field}.name"));
                let current = name.bytes();
                if current.is_empty() {
                    continue;
                }
                let restored = restore_sanitized_tool_name(Some(map), &current);
                if name.kind == Kind::String && restored == *current {
                    continue;
                }
                gj::set_str(
                    &mut chunk,
                    &format!("candidates.{ci}.content.parts.{pi}.{field}.name"),
                    &restored,
                );
            }
        }
    }
    chunk
}

/// ConvertAntigravityResponseToGeminiNonStream: the unwrapped response with restored
/// usage and names; every candidate without a finish reason gets `STOP`.
fn non_stream(original: &[u8], body: &[u8]) -> Vec<u8> {
    let response = gj::get(body, "response");
    let map = disambiguated_tool_name_map(original);
    let mut chunk = if response.exists() {
        restore_names(restore_usage(response.raw.to_vec()), &map, &NAME_FIELDS)
    } else {
        restore_names(body.to_vec(), &map, &NAME_FIELDS)
    };
    let candidates = gj::get(&chunk, "candidates").into_owned();
    if candidates.is_array() {
        for (i, candidate) in candidates.array().iter().enumerate() {
            if candidate.get("finishReason").bytes().is_empty() {
                gj::set_str(&mut chunk, &format!("candidates.{i}.finishReason"), "STOP");
            }
        }
    }
    chunk
}

pub fn go_stream(ctx: &ResponseCtx<'_>) -> Box<dyn GoStream> {
    Box::new(Stream {
        names: disambiguated_tool_name_map(ctx.original_request),
        ..Stream::default()
    })
}

/// ConvertAntigravityResponseToGemini as the Antigravity executor runs it (`alt` is
/// always empty there): each chunk is the unwrapped `response`, and `[DONE]` closes a
/// stream that produced output but no finish reason with a synthetic terminal chunk.
// ponytail: the non-empty `alt` branch (JSON-array chunks) is unreachable from the
// Antigravity executor, which sets `alt` to "" for streams; it is not ported.
#[derive(Default)]
struct Stream {
    names: HashMap<Vec<u8>, Vec<u8>>,
    saw_response: bool,
    saw_finish_reason: bool,
    model_version: Vec<u8>,
    response_id: Vec<u8>,
    usage: Vec<u8>,
}

const USAGE_PATHS: [&str; 4] = [
    "response.usageMetadata",
    "response.cpaUsageMetadata",
    "usageMetadata",
    "cpaUsageMetadata",
];

/// hasAntigravityResponsePayload: candidates or non-empty usage, not a bare envelope.
pub(crate) fn has_response_payload(raw: &[u8]) -> bool {
    ["response.candidates", "candidates"].iter().any(|p| {
        let candidates = gj::get(raw, *p);
        candidates.is_array() && !candidates.array().is_empty()
    }) || USAGE_PATHS.iter().any(|p| {
        let usage = gj::get(raw, *p);
        usage.is_object() && !usage.map().is_empty()
    })
}

fn first_string(raw: &[u8], paths: [&str; 2]) -> Vec<u8> {
    paths
        .iter()
        .map(|p| gj::get(raw, *p).bytes().into_owned())
        .find(|v| !v.is_empty())
        .unwrap_or_default()
}

impl Stream {
    fn observe(&mut self, raw: &[u8]) {
        if !self.saw_response {
            self.saw_response = has_response_payload(raw);
        }
        if !self.saw_finish_reason {
            // A blocked prompt has no candidate to finish.
            self.saw_finish_reason = crate::gemini_stream::prompt_blocked(&gj::get(raw, "response"))
                || crate::gemini_stream::prompt_blocked(&gj::parse(raw))
                || ["response.candidates", "candidates"].iter().any(|p| {
                    gj::get(raw, *p)
                        .array()
                        .iter()
                        .any(|c| !c.get("finishReason").bytes().is_empty())
                });
        }
        if self.model_version.is_empty() {
            self.model_version = first_string(raw, ["response.modelVersion", "modelVersion"]);
        }
        if self.response_id.is_empty() {
            self.response_id = first_string(raw, ["response.responseId", "responseId"]);
        }
        if let Some(usage) = USAGE_PATHS.iter().map(|p| gj::get(raw, *p)).find(Res::exists) {
            self.usage = usage.raw.to_vec();
        }
    }

    /// syntheticTerminalChunk, in upstream key order.
    fn terminal_chunk(&self) -> Vec<u8> {
        let mut chunk =
            br#"{"candidates":[{"content":{"role":"model","parts":[{"text":""}]},"finishReason":"STOP"}]}"#.to_vec();
        if !self.usage.is_empty() {
            gj::set_raw(&mut chunk, "usageMetadata", &self.usage);
        }
        if !self.model_version.is_empty() {
            gj::set_str(&mut chunk, "modelVersion", &self.model_version);
        }
        if !self.response_id.is_empty() {
            gj::set_str(&mut chunk, "responseId", &self.response_id);
        }
        chunk
    }
}

impl GoStream for Stream {
    fn line(&mut self, line: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
        let raw = match line.strip_prefix(b"data:") {
            Some(rest) => trim_space(rest),
            None => line,
        };
        if raw == b"[DONE]" {
            if !self.saw_response || self.saw_finish_reason {
                return Ok(vec![]);
            }
            self.saw_finish_reason = true;
            return Ok(vec![self.terminal_chunk()]);
        }
        self.observe(raw);
        let response = gj::get(raw, "response");
        if !response.exists() {
            return Ok(vec![vec![]]);
        }
        let chunk = restore_names(restore_usage(response.raw.to_vec()), &self.names, &NAME_FIELDS);
        Ok(vec![chunk])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn antigravity_answer_count_unwraps_the_prompt() {
        let ctx = RequestCtx {
            model: "gemini-3-flash",
        };
        let bare = br#"{"contents":[{"role":"user","parts":[{"text":"hello"}]}]}"#;
        let wrapped = [b"{\"generateContentRequest\":".as_slice(), bare, b"}"].concat();
        assert_eq!(
            translate_count(&ctx, &wrapped).unwrap(),
            translate_count(&ctx, bare).unwrap()
        );
    }
}
