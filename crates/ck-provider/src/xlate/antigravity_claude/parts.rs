//! Claude content blocks and model turns as Gemini parts.

use super::*;
use crate::xlate::antigravity_support::gemini_responses::http_file_part;

// ---------------------------------------------------------------------------------------
// Request

/// The parts of one message, with the detached signature waiting for its target part.
#[derive(Default)]
pub(super) struct Parts {
    pub(super) items: Vec<Vec<u8>>,
    pub(super) pending: Vec<u8>,
    pub(super) pending_kind: Vec<u8>,
    /// [`neighbour_kinds`] of the message's blocks, read at the first carrier that asks.
    neighbours: Option<(Vec<&'static str>, Vec<&'static str>)>,
    /// The last part with a call or text among the first `read` items. Each part is read
    /// once, however many carriers follow it.
    last: Option<Semantic>,
    read: usize,
}

/// A part a trailing signature can go to.
struct Semantic {
    at: usize,
    kind: &'static str,
    /// Its trimmed `thoughtSignature`; `None` without the key.
    signature: Option<Vec<u8>>,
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

    /// geminiClaudeCarrierMatchesAdjacent: the nearest semantic block of block `j` in
    /// `direction`, skipping empty thinking blocks, has the carrier's target kind.
    pub(super) fn matches_adjacent(&mut self, blocks: &[Res<'_>], j: usize, direction: &[u8], target: &[u8]) -> bool {
        let (before, after) = self.neighbours.get_or_insert_with(|| neighbour_kinds(blocks));
        let kind = if direction == PREVIOUS.as_bytes() {
            before[j]
        } else {
            after[j]
        };
        !kind.is_empty() && (target == ANY.as_bytes() || target == kind.as_bytes())
    }

    /// Places a signature that follows its part: on the last call or text when that has
    /// none (or the skip sentinel on a call, for a `backward` one), else in a carrier, or
    /// waiting for the next part when there is no call or text yet. `target`: the kind a
    /// marked carrier asks for, empty for an unmarked one.
    pub(super) fn attach_trailing(&mut self, signature: &[u8], target: &[u8], backward: bool) {
        for (at, item) in self.items.iter().enumerate().skip(self.read) {
            let part = gj::parse(item);
            let kind = if part.get("functionCall").exists() {
                FUNCTION
            } else if !part.get("text").bytes().is_empty() {
                TEXT
            } else {
                continue;
            };
            let held = part.get("thoughtSignature");
            let held = held.exists().then(|| trim_space(&held.bytes()).to_vec());
            self.last = Some(Semantic {
                at,
                kind,
                signature: held,
            });
        }
        self.read = self.items.len();
        let found_semantic = self.last.is_some();
        if let Some(last) = &mut self.last
            && (target.is_empty() || target == ANY.as_bytes() || target == last.kind.as_bytes())
        {
            let held = last.signature.as_deref().unwrap_or_default();
            if held.is_empty()
                || (backward
                    && last.kind == FUNCTION
                    && held == crate::signature::GEMINI_SKIP_THOUGHT_SIGNATURE_VALIDATOR.as_bytes())
            {
                // An empty value already there is not written again.
                if !(signature.is_empty() && last.signature.is_some()) {
                    gj::set_str(&mut self.items[last.at], "thoughtSignature", signature);
                    last.signature = Some(trim_space(signature).to_vec());
                }
                return;
            }
        }
        if found_semantic || backward {
            self.carrier(signature);
        } else {
            self.set_pending(signature, target);
        }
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

/// A document needs both the MIME type and payload to be sent inline.
pub(super) fn base64_inline_data(source: &Res<'_>) -> Option<Vec<u8>> {
    let mime = source.get("media_type").bytes();
    let data = source.get("data").bytes();
    if mime.is_empty() || data.is_empty() {
        return None;
    }
    let mut inline = b"{}".to_vec();
    gj::set_str(&mut inline, "mimeType", &mime);
    gj::set_str(&mut inline, "data", &data);
    let mut part = b"{}".to_vec();
    gj::set_raw(&mut part, "inlineData", inline);
    Some(part)
}

pub(super) fn image_part(source: &Res<'_>) -> Option<Vec<u8>> {
    match source.get("type").bytes().as_ref() {
        b"base64" => Some(inline_data(source)),
        b"url" => url_part(source, true),
        _ => None,
    }
}

pub(super) fn url_part(source: &Res<'_>, image: bool) -> Option<Vec<u8>> {
    http_file_part(
        &source.get("url").bytes(),
        &source.get("media_type").bytes(),
        b"",
        image,
    )
}

fn tool_result_media(block: &Res<'_>) -> Option<Vec<u8>> {
    let source = block.get("source");
    match block.get("type").bytes().as_ref() {
        b"image" => image_part(&source),
        b"document" if source.get("type").bytes().as_ref() == b"url" => url_part(&source, false),
        _ => None,
    }
}

/// Keep tool result attachments separate from the result value.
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
        let (mut media, mut others) = (vec![], vec![]);
        for item in result.array() {
            if let Some(part) = tool_result_media(&item) {
                media.push(part);
            } else {
                others.push(item.raw.to_vec());
            }
        }
        match others.len() {
            0 => {
                gj::set_str(&mut response, "response.result", "");
            }
            1 => set_function_response_raw(&mut response, "response.result", &others[0]),
            _ => set_function_response_raw(&mut response, "response.result", &gj::join(&others)),
        }
        if !media.is_empty() {
            gj::set_raw(&mut response, "parts", gj::join(&media));
        }
    } else if result.is_object() {
        if let Some(media) = tool_result_media(&result) {
            gj::set_raw(&mut response, "parts", gj::join(&[media]));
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

/// `object` with only the members named in `keep`, byte for byte as `sjson.DeleteBytes` of
/// each other one leaves it, in one pass instead of one rewrite per deleted member.
fn keep_members(object: &[u8], keep: &[&[u8]]) -> Vec<u8> {
    let mut out = vec![b'{'];
    let mut kept = false;
    // Where the current member starts, past the `{` or `,` before it.
    let mut open = 1;
    // The space between the last value and its `,` or `}`.
    let mut space: &[u8] = b"";
    gj::parse(object).each(|key, value| {
        let end = value.index + value.raw.len();
        let close = object[end..]
            .iter()
            .position(|&c| c == b',' || c == b'}')
            .map_or(object.len(), |n| end + n);
        space = &object[end..close];
        if keep.contains(&key.bytes().as_ref()) {
            if kept {
                out.push(b',');
            }
            out.extend_from_slice(object.get(open..close).unwrap_or_default());
            kept = true;
        } else if kept {
            out.extend_from_slice(space);
        }
        open = close + 1;
        true
    });
    if !kept {
        out.extend_from_slice(space);
    }
    out.push(b'}');
    out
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
    let mut work = crate::gemini_schema::SchemaWork::default();
    for tool in tools.array() {
        if is_typed_web_search(&tool.get("type").bytes()) {
            continue;
        }
        let schema = tool.get("input_schema");
        if !schema.is_object() {
            continue;
        }
        let cleaned = crate::gemini_schema::for_antigravity(&schema.raw, &mut work);
        let mut decl = tool.raw.to_vec();
        gj::delete(&mut decl, "input_schema");
        gj::set_raw(&mut decl, "parametersJsonSchema", cleaned);
        let name = gj::get(&decl, "name").into_owned();
        let mapped = map_sanitized_function_name(names, &name.bytes());
        if name.kind != Kind::String || mapped != *name.bytes() {
            gj::set_str(&mut decl, "name", &mapped);
        }
        declarations.push(keep_members(&decl, &ALLOWED));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_members_leaves_what_one_delete_each_leaves() {
        const KEEP: [&[u8]; 2] = [b"name", b"description"];
        for object in [
            r#"{"type":"x","name":"f","cache_control":{"a":[1,2]},"description":"d","strict":true}"#,
            r#"{ "type" : "x" , "name" : "f" , "strict" : 1 }"#,
            r#"{ "type" : "x" , "strict" : 1 }"#,
            r#"{"name":"f" ,"type":null , "more":"m" }"#,
            r#"{"name":"f","description":"d"}"#,
        ] {
            let mut want = object.as_bytes().to_vec();
            for (key, _) in gj::parse(object.as_bytes()).map() {
                if !KEEP.contains(&key.as_slice()) {
                    gj::delete(&mut want, &key);
                }
            }
            let got = keep_members(object.as_bytes(), &KEEP);
            assert_eq!(
                String::from_utf8_lossy(&got),
                String::from_utf8_lossy(&want),
                "{object}"
            );
        }
    }

    #[test]
    fn many_extra_tool_members_are_dropped() {
        let extra: String = (0..200_000).map(|i| format!(r#","x{i}":0"#)).collect();
        let raw = format!(r#"{{"tools":[{{"name":"f","input_schema":{{"type":"object"}}{extra}}}]}}"#);
        let tools = function_tools(raw.as_bytes(), &HashMap::new()).unwrap();
        let declaration = gj::get(&tools, "0.functionDeclarations.0");
        let keys: Vec<Vec<u8>> = declaration.map().into_iter().map(|(key, _)| key).collect();
        assert_eq!(keys, [&b"name"[..], b"parametersJsonSchema"]);
    }
}
