// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/gemini_gemini.rs
//! Gemini -> Gemini (internal/translator/gemini/gemini): a request normalizer, passthrough
//! responses and Gemini's token-count shape.

use crate::json::{self as gj, Res};
pub(crate) use crate::xlate::antigravity_support::gemini_gemini::*;
use crate::xlate::{Error, Registered, ResponseCtx, common::trim_space, stream};

pub static PAIR: Registered = registered!(
    Gemini -> Gemini,
    request: |_, body| Ok(convert(body)),
    non_stream: |_, body| Ok(body.to_vec()),
    go_stream: go_stream,
    token_count: Some(token_count),
);

use crate::gemini_payload::normalize_contents;
/// Gemini and Vertex retain the historical schema rewrites and safety settings.
pub(crate) fn convert(input: &[u8]) -> Vec<u8> {
    if !gj::get(input, "contents").exists() {
        return attach_default_safety_settings(input.to_vec(), "safetySettings");
    }
    let mut raw = input.to_vec();
    let tools = gj::get(input, "tools");
    if tools.is_array() {
        let mut items = vec![];
        let mut changed = false;
        tools.each(|_, tool_res| {
            let mut tool = tool_res.raw.to_vec();
            let declarations = tool_res.get("functionDeclarations");
            if declarations.exists() {
                gj::set_raw(&mut tool, "function_declarations", &declarations.raw);
                gj::delete(&mut tool, "functionDeclarations");
                changed = true;
            }
            let declarations = gj::get(&tool, "function_declarations").into_owned();
            if declarations.is_array() {
                let mut decls = vec![];
                let mut decls_changed = false;
                declarations.each(|_, decl_res| {
                    let mut decl = decl_res.raw.to_vec();
                    let parameters = decl_res.get("parameters");
                    if parameters.exists() {
                        gj::set_raw(&mut decl, "parametersJsonSchema", &parameters.raw);
                        gj::delete(&mut decl, "parameters");
                        decls_changed = true;
                    }
                    decls.push(decl);
                    true
                });
                if decls_changed {
                    gj::set_raw(&mut tool, "function_declarations", gj::join(&decls));
                    changed = true;
                }
            }
            items.push(tool);
            true
        });
        if changed {
            gj::set_raw(&mut raw, "tools", gj::join(&items));
        }
    }

    let mut out = normalize_contents(&raw);
    if gj::get(&raw, "generationConfig.responseSchema").exists() {
        // Go keeps its empty result when a schema rename fails.
        let value = gj::get(&out, "generationConfig.responseSchema").into_owned();
        out = if value.exists() {
            gj::try_set_raw(&out, "generationConfig.responseJsonSchema", &value.raw)
                .and_then(|next| gj::try_delete(&next, "generationConfig.responseSchema"))
                .unwrap_or_default()
        } else {
            vec![]
        };
    }
    out = backfill_function_response_names(out);
    attach_default_safety_settings(out, "safetySettings")
}

/// AI Studio preserves the client's schema dialects and omitted safety policy.
pub(crate) fn convert_aistudio(input: &[u8]) -> Vec<u8> {
    backfill_function_response_names(normalize_contents(input))
}

/// Function-call names of a model turn, in order.
fn call_names(content: &Res<'_>) -> Vec<Vec<u8>> {
    let mut names = vec![];
    content.get("parts").each(|_, part| {
        if part.get("functionCall").exists() {
            names.push(part.get("functionCall.name").bytes().into_owned());
        }
        true
    });
    names
}

fn blank_response_name(part: &Res<'_>) -> bool {
    trim_space(&part.get("functionResponse.name").bytes()).is_empty()
}

fn needs_response_names(contents: &Res<'_>, pending: &mut Vec<Vec<u8>>) -> bool {
    let mut needed = false;
    contents.each(|_, content| {
        if content.get("role").bytes().as_ref() == b"model" {
            *pending = call_names(&content);
            return true;
        }
        if pending.is_empty() {
            return true;
        }
        let mut index = 0;
        content.get("parts").each(|_, part| {
            if part.get("functionResponse").exists() {
                if blank_response_name(&part) && index < pending.len() {
                    needed = true;
                    return false;
                }
                index += 1;
            }
            true
        });
        pending.clear();
        !needed
    });
    needed
}

/// backfillEmptyFunctionResponseNames: an empty functionResponse.name takes the name of
/// the matching call in the preceding model turn.
fn backfill_function_response_names(data: Vec<u8>) -> Vec<u8> {
    let contents = gj::get(&data, "contents");
    if !contents.exists() {
        return data;
    }
    let mut can_batch = contents.is_array();
    if can_batch {
        contents.each(|_, content| {
            let parts = content.get("parts");
            can_batch = !(parts.exists() && !parts.is_array());
            can_batch
        });
    }
    if !can_batch {
        return backfill_legacy(&data, &contents);
    }

    let mut pending: Vec<Vec<u8>> = vec![];
    if !needs_response_names(&contents, &mut pending) {
        return data;
    }

    let mut changed = false;
    let mut items = vec![];
    pending.clear();
    contents.each(|_, content| {
        let mut raw = content.raw.to_vec();
        if content.get("role").bytes().as_ref() == b"model" {
            pending = call_names(&content);
            items.push(raw);
            return true;
        }
        if !pending.is_empty() {
            let mut index = 0;
            let mut parts_changed = false;
            let mut parts = vec![];
            content.get("parts").each(|_, part| {
                let mut part_raw = part.raw.to_vec();
                if part.get("functionResponse").exists() {
                    if blank_response_name(&part) && index < pending.len() {
                        gj::set_str(&mut part_raw, "functionResponse.name", &pending[index]);
                        parts_changed = true;
                    }
                    index += 1;
                }
                parts.push(part_raw);
                true
            });
            if parts_changed {
                gj::set_raw(&mut raw, "parts", gj::join(&parts));
                changed = true;
            }
            pending.clear();
        }
        items.push(raw);
        true
    });
    if !changed {
        return data;
    }
    gj::try_set_raw(&data, "contents", gj::join(&items)).unwrap_or(data)
}

fn backfill_legacy(data: &[u8], contents: &Res<'_>) -> Vec<u8> {
    let mut out = data.to_vec();
    let mut pending: Vec<Vec<u8>> = vec![];
    contents.each(|content_index, content| {
        if content.get("role").bytes().as_ref() == b"model" {
            pending = call_names(&content);
            return true;
        }
        if !pending.is_empty() {
            let mut index = 0;
            content.get("parts").each(|part_index, part| {
                if part.get("functionResponse").exists() {
                    if blank_response_name(&part) && index < pending.len() {
                        let path = format!(
                            "contents.{}.parts.{}.functionResponse.name",
                            content_index.int(),
                            part_index.int()
                        );
                        gj::set_str(&mut out, &path, &pending[index]);
                    }
                    index += 1;
                }
                true
            });
            pending.clear();
        }
        true
    });
    out
}

pub fn go_stream(_: &ResponseCtx<'_>) -> Box<dyn stream::GoStream> {
    Box::new(Passthrough)
}

/// PassthroughGeminiResponseStream: a `data:` payload is trimmed, `[DONE]` is dropped,
/// anything else is forwarded as is.
struct Passthrough;

impl stream::GoStream for Passthrough {
    fn line(&mut self, line: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
        let payload = match line.strip_prefix(b"data:") {
            Some(rest) => trim_space(rest),
            None => line,
        };
        if payload == b"[DONE]" {
            return Ok(vec![]);
        }
        Ok(vec![payload.to_vec()])
    }
}

// ---------------------------------------------------------------------------------------
// Shared Gemini content helpers (translator/common/gemini.go, util/claude_tool_result.go)

/// util.ClaudeToolResult.
pub(crate) struct ClaudeToolResult {
    pub result: Vec<u8>,
    pub raw: bool,
    /// (MIME type, base64 data) of base64 image blocks.
    pub images: Vec<(Vec<u8>, Vec<u8>)>,
}

fn base64_image(block: &Res<'_>) -> Option<Option<(Vec<u8>, Vec<u8>)>> {
    if block.get("type").bytes().as_ref() != b"image" || block.get("source.type").bytes().as_ref() != b"base64" {
        return None;
    }
    let data = block.get("source.data").bytes().into_owned();
    Some((!data.is_empty()).then(|| (block.get("source.media_type").bytes().into_owned(), data)))
}

/// util.ConvertClaudeToolResultContent: strings stay strings, one non-image block is its
/// raw JSON, several become a raw array, and base64 images are split out.
pub(crate) fn claude_tool_result(content: &Res<'_>) -> ClaudeToolResult {
    let empty = || ClaudeToolResult {
        result: vec![],
        raw: false,
        images: vec![],
    };
    if content.kind == crate::json::Kind::String {
        return ClaudeToolResult {
            result: content.s.to_vec(),
            ..empty()
        };
    }
    if content.is_array() {
        let mut images = vec![];
        let mut count = 0;
        let mut last = vec![];
        let mut filtered = b"[]".to_vec();
        content.each(|_, block| {
            if let Some(image) = base64_image(&block) {
                images.extend(image);
                return true;
            }
            count += 1;
            last = block.raw.to_vec();
            gj::set_raw(&mut filtered, "-1", &block.raw);
            true
        });
        return match count {
            0 => ClaudeToolResult { images, ..empty() },
            1 => ClaudeToolResult {
                result: last,
                raw: true,
                images,
            },
            _ => ClaudeToolResult {
                result: filtered,
                raw: true,
                images,
            },
        };
    }
    if content.is_object() {
        return match base64_image(content) {
            Some(image) => ClaudeToolResult {
                images: image.into_iter().collect(),
                ..empty()
            },
            None => ClaudeToolResult {
                result: content.raw.to_vec(),
                raw: true,
                images: vec![],
            },
        };
    }
    if !content.raw.is_empty() {
        return ClaudeToolResult {
            result: content.raw.to_vec(),
            raw: true,
            images: vec![],
        };
    }
    empty()
}
