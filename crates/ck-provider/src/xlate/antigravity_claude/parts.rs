//! Claude content blocks and model turns as Gemini parts.

use super::*;

// ---------------------------------------------------------------------------------------
// Request

pub(super) const SKIP: &str = "skip_thought_signature_validator";

/// The parts of one message, with the detached signature waiting for its target part.
pub(super) struct Parts {
    pub(super) items: Vec<Vec<u8>>,
    pub(super) pending: Vec<u8>,
    pub(super) pending_kind: Vec<u8>,
}

impl Parts {
    /// A detached signature carrier part.
    pub(super) fn carrier(&mut self, signature: &[u8]) {
        let mut carrier = br#"{"text":"","thoughtSignature":""}"#.to_vec();
        gj::set_str(&mut carrier, "thoughtSignature", signature);
        self.items.push(carrier);
    }

    pub(super) fn clear_pending(&mut self) {
        self.pending.clear();
        self.pending_kind.clear();
    }

    pub(super) fn set_pending(&mut self, signature: &[u8], kind: &[u8]) {
        if !self.pending.is_empty() {
            let pending = std::mem::take(&mut self.pending);
            self.carrier(&pending);
        }
        self.pending = signature.to_vec();
        self.pending_kind = kind.to_vec();
    }

    pub(super) fn pending_targets(&self, kind: &str) -> bool {
        matches!(self.pending_kind.as_slice(), b"" | b"any") || self.pending_kind == kind.as_bytes()
    }
}

/// An `inlineData` object from a base64 image source.
pub(super) fn inline_data(source: &Res<'_>) -> Vec<u8> {
    let mut inline = b"{}".to_vec();
    let mime = source.get("media_type").bytes();
    if !mime.is_empty() {
        gj::set_str(&mut inline, "mimeType", &mime);
    }
    let data = source.get("data").bytes();
    if !data.is_empty() {
        gj::set_str(&mut inline, "data", &data);
    }
    let mut part = b"{}".to_vec();
    gj::set_raw(&mut part, "inlineData", inline);
    part
}

/// claudeBase64InlineData: a document's base64 source as an `inlineData` part; a file
/// id or URL carries no bytes, so it has none.
pub(super) fn base64_inline_data(source: &Res<'_>) -> Option<Vec<u8>> {
    let mime = source.get("media_type").bytes();
    let data = source.get("data").bytes();
    if source.get("type").bytes().as_ref() != b"base64" || mime.is_empty() || data.is_empty() {
        return None;
    }
    let mut inline = b"{}".to_vec();
    gj::set_str(&mut inline, "mimeType", &mime);
    gj::set_str(&mut inline, "data", &data);
    let mut part = b"{}".to_vec();
    gj::set_raw(&mut part, "inlineData", inline);
    Some(part)
}

fn is_base64_image(block: &Res<'_>) -> bool {
    block.get("type").bytes().as_ref() == b"image" && block.get("source.type").bytes().as_ref() == b"base64"
}

/// A tool_result block as a `functionResponse` part; images go to its `parts`.
pub(super) fn tool_result_part(
    block: &Res<'_>,
    names: &HashMap<Vec<u8>, Vec<u8>>,
    tool_names: &HashMap<Vec<u8>, Vec<u8>>,
) -> Option<Vec<u8>> {
    let call_id = block.get("tool_use_id").bytes().into_owned();
    if call_id.is_empty() {
        return None;
    }
    let name = tool_names.get(&call_id).cloned().unwrap_or_else(|| {
        // The ID minus its last two dash-separated segments, else the ID itself.
        let segments: Vec<&[u8]> = call_id.split(|&c| c == b'-').collect();
        let derived = if segments.len() > 2 {
            segments[..segments.len() - 2].join(&b'-')
        } else {
            vec![]
        };
        if derived.is_empty() { call_id.clone() } else { derived }
    });
    let result = block.get("content");
    let mut response = b"{}".to_vec();
    gj::set_str(&mut response, "id", &call_id);
    gj::set_str(&mut response, "name", map_sanitized_function_name(names, &name));
    if result.kind == Kind::String {
        gj::set_str(&mut response, "response.result", &result.s);
    } else if result.is_array() {
        let (images, others): (Vec<Res<'_>>, Vec<Res<'_>>) = result.array().into_iter().partition(is_base64_image);
        let others: Vec<Vec<u8>> = others.iter().map(|r| r.raw.to_vec()).collect();
        match others.len() {
            0 => {
                gj::set_str(&mut response, "response.result", "");
            }
            1 => set_function_response_raw(&mut response, "response.result", &others[0]),
            _ => set_function_response_raw(&mut response, "response.result", &gj::join(&others)),
        }
        if !images.is_empty() {
            let images: Vec<Vec<u8>> = images.iter().map(|i| inline_data(&i.get("source"))).collect();
            gj::set_raw(&mut response, "parts", gj::join(&images));
        }
    } else if result.is_object() {
        if is_base64_image(&result) {
            gj::set_raw(&mut response, "parts", gj::join(&[inline_data(&result.get("source"))]));
            gj::set_str(&mut response, "response.result", "");
        } else {
            set_function_response_result(&mut response, "response.result", &result);
        }
    } else if !result.raw.is_empty() {
        set_function_response_result(&mut response, "response.result", &result);
    } else {
        gj::set_str(&mut response, "response.result", "");
    }
    let mut part = b"{}".to_vec();
    gj::set_raw(&mut part, "functionResponse", response);
    Some(part)
}

/// The function-call arguments Go keeps: objects as is, JSON-object strings parsed, null
/// as `{}`, anything else raw; absent input gives no call.
pub(super) fn tool_use_args(input: &Res<'_>) -> Vec<u8> {
    if input.is_object() {
        return input.raw.to_vec();
    }
    if !input.exists() {
        return vec![];
    }
    match input.kind {
        Kind::String => {
            let parsed = gj::parse(&input.s);
            if parsed.is_object() {
                parsed.raw.to_vec()
            } else {
                input.raw.to_vec()
            }
        }
        Kind::Null => b"{}".to_vec(),
        _ => input.raw.to_vec(),
    }
}

/// Model parts reordered: thinking, then regular content, then function calls and the
/// signature carriers that follow a call.
pub(super) fn reorder_model_parts(content: &mut Vec<u8>, parts: &[Vec<u8>]) {
    let (mut thinking, mut regular, mut trailing) = (vec![], vec![], vec![]);
    let mut needs_reorder = false;
    let mut previous = -1;
    let mut seen_call = false;
    for raw in parts {
        let part = gj::parse(raw);
        let text = part.get("text");
        let carrier =
            text.exists() && text.bytes().is_empty() && !trim_space(&part.get("thoughtSignature").bytes()).is_empty();
        let call = part.get("functionCall").exists();
        let category = if part.get("thought").bool() {
            thinking.push(raw.clone());
            0
        } else if call || (carrier && seen_call) {
            trailing.push(raw.clone());
            seen_call |= call;
            2
        } else {
            regular.push(raw.clone());
            1
        };
        needs_reorder |= category < previous;
        previous = category;
    }
    if needs_reorder {
        thinking.extend(regular);
        thinking.extend(trailing);
        gj::set_raw(content, "parts", gj::join(&thinking));
    }
}

/// The `tools` value for the request: one tool holding the deduplicated declarations made
/// from tools with an object `input_schema` (typed web search tools are skipped).
pub(super) fn function_tools(raw: &[u8], names: &HashMap<Vec<u8>, Vec<u8>>) -> Option<Vec<u8>> {
    const ALLOWED: [&[u8]; 7] = [
        b"name",
        b"description",
        b"behavior",
        b"parameters",
        b"parametersJsonSchema",
        b"response",
        b"responseJsonSchema",
    ];
    let tools = gj::get(raw, "tools");
    if !tools.is_array() {
        return None;
    }
    let mut declarations = vec![];
    for tool in tools.array() {
        if is_typed_web_search(&tool.get("type").bytes()) {
            continue;
        }
        let schema = tool.get("input_schema");
        if !schema.is_object() {
            continue;
        }
        let cleaned = crate::gemini_schema::for_antigravity(&schema.raw);
        let mut decl = tool.raw.to_vec();
        gj::delete(&mut decl, "input_schema");
        gj::set_raw(&mut decl, "parametersJsonSchema", cleaned);
        let name = gj::get(&decl, "name").into_owned();
        let mapped = map_sanitized_function_name(names, &name.bytes());
        if name.kind != Kind::String || mapped != *name.bytes() {
            gj::set_str(&mut decl, "name", &mapped);
        }
        let keys: Vec<Vec<u8>> = gj::parse(&decl).map().into_iter().map(|(k, _)| k).collect();
        for key in keys {
            if !ALLOWED.contains(&key.as_slice()) {
                gj::delete(&mut decl, String::from_utf8_lossy(&key).as_ref());
            }
        }
        declarations.push(decl);
    }
    if declarations.is_empty() {
        return None;
    }
    let deduplicated = crate::xlate::antigravity_chat::deduplicate_declarations(&gj::join(&declarations));
    if gj::parse(&deduplicated).array().is_empty() {
        return None;
    }
    let mut node = br#"{"functionDeclarations":[]}"#.to_vec();
    gj::set_raw(&mut node, "functionDeclarations", &deduplicated);
    Some(gj::join(&[node]))
}

/// common.SplitGeminiFunctionResponseTurns: function responses get their own user turn,
/// and after a model turn with calls, response turns come before other user turns.
pub(crate) fn split_function_response_turns(contents: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    use crate::xlate::antigravity_support::gemini_gemini::has_function_response;
    if contents.is_empty() {
        return contents;
    }
    let is_user = |c: &[u8]| gj::get(c, "role").bytes().as_ref() == b"user";
    let mut split = vec![];
    for turn in contents {
        if !is_user(&turn) || !has_function_response(&turn) {
            split.push(turn);
            continue;
        }
        let (responses, others): (Vec<Res<'_>>, Vec<Res<'_>>) = gj::get(&turn, "parts")
            .array()
            .into_iter()
            .partition(|p| p.get("functionResponse").exists() || p.get("function_response").exists());
        let rebuild = |parts: &[Res<'_>]| -> Option<Result<Vec<u8>, String>> {
            (!parts.is_empty()).then(|| {
                let raws: Vec<Vec<u8>> = parts.iter().map(|p| p.raw.to_vec()).collect();
                gj::try_set_raw(&turn, "parts", gj::join(&raws))
            })
        };
        match (rebuild(&responses), rebuild(&others)) {
            (Some(Err(_)), _) | (_, Some(Err(_))) => split.push(turn.clone()),
            (response_turn, other_turn) => {
                split.extend(response_turn.and_then(Result::ok));
                split.extend(other_turn.and_then(Result::ok));
            }
        }
    }
    let has_call = |c: &[u8]| {
        let mut found = false;
        gj::get(c, "parts").each(|_, part| {
            found = part.get("functionCall").exists() || part.get("function_call").exists();
            !found
        });
        found
    };
    let mut out: Vec<Vec<u8>> = vec![];
    let mut i = 0;
    while i < split.len() {
        if !is_user(&split[i]) {
            out.push(split[i].clone());
            i += 1;
            continue;
        }
        let after_call = out
            .last()
            .is_some_and(|last| gj::get(last, "role").bytes().as_ref() == b"model" && has_call(last));
        let mut j = i;
        let mut has_response = false;
        while j < split.len() && is_user(&split[j]) {
            has_response |= has_function_response(&split[j]);
            j += 1;
        }
        let run = &split[i..j];
        if after_call && has_response && run.len() > 1 {
            let mut response_parts = vec![];
            let mut others = vec![];
            for turn in run {
                if has_function_response(turn) {
                    response_parts.extend(gj::get(turn, "parts").array().iter().map(|p| p.raw.to_vec()));
                } else {
                    others.push(turn.clone());
                }
            }
            if !response_parts.is_empty() {
                let mut turn = br#"{"role":"user","parts":[]}"#.to_vec();
                gj::set_raw(&mut turn, "parts", gj::join(&response_parts));
                out.push(turn);
            }
            out.extend(others);
        } else {
            out.extend(run.iter().cloned());
        }
        i = j;
    }
    out
}
