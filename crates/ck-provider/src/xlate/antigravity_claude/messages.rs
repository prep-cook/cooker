//! The system prompt and the messages of a Claude request as Gemini parts and turns.

use super::*;
use crate::xlate::antigravity_support::gemini_chat_request::text_part;

/// The `system` prompt's parts, without Claude Code's attribution text.
pub(super) fn system_instruction_parts(raw: &[u8]) -> Vec<Vec<u8>> {
    let mut system_parts = vec![];
    let system = gj::get(raw, "system");
    if system.is_array() {
        for item in system.array() {
            let kind = item.get("type");
            if kind.kind != Kind::String || kind.s.as_ref() != b"text" {
                continue;
            }
            let prompt = item.get("text").bytes();
            if is_claude_code_attribution_text(&prompt) {
                continue;
            }
            let mut part = b"{}".to_vec();
            if !prompt.is_empty() {
                gj::set_str(&mut part, "text", &prompt);
            }
            system_parts.push(part);
        }
    } else if system.kind == Kind::String && !is_claude_code_attribution_text(&system.s) {
        let mut part = br#"{"text":""}"#.to_vec();
        gj::set_str(&mut part, "text", &system.s);
        system_parts.push(part);
    }
    system_parts
}

/// The `messages` as turns. A thinking block without a usable signature clears
/// `translate_thoughts`.
pub(super) fn message_turns(
    model: &str,
    raw: &[u8],
    names: &HashMap<Vec<u8>, Vec<u8>>,
    drops: &mut UserTurnDrops,
    translate_thoughts: &mut bool,
) -> Vec<Vec<u8>> {
    let mut contents = vec![];
    let mut tool_names: HashMap<Vec<u8>, Vec<u8>> = HashMap::new();
    let mut pending_tool_use_ids: Vec<Vec<u8>> = vec![];
    let messages = gj::get(raw, "messages");
    if !messages.is_array() {
        return contents;
    }
    for message in messages.array() {
        let role = message.get("role");
        if role.kind != Kind::String {
            continue;
        }
        let original = role.s.to_vec();
        let system_like = original == b"system" || original == b"developer";
        let preceding = if system_like {
            vec![]
        } else {
            std::mem::take(&mut pending_tool_use_ids)
        };
        let role: &[u8] = match original.as_slice() {
            b"assistant" => b"model",
            b"system" | b"developer" => b"user",
            other => other,
        };
        let body = message.get("content");
        if system_like || !body.is_array() {
            contents.extend(plain_turn(role, system_like, &body));
            continue;
        }
        let mut blocks = body.array();
        if original == b"user" {
            blocks = align_claude_tool_results(blocks, &preceding);
        }
        let mut parts = Parts::default();
        for (j, block) in blocks.iter().enumerate() {
            let kind = block.get("type");
            if kind.kind != Kind::String {
                continue;
            }
            match kind.s.as_ref() {
                b"thinking" => {
                    if original == b"assistant" {
                        thinking_block(model, &blocks, j, &mut parts, translate_thoughts);
                    }
                }
                b"text" => text_block(block, &mut parts),
                b"tool_use" => {
                    if let Some(id) = tool_use_block(model, block, names, &mut tool_names, &mut parts)
                        && original == b"assistant"
                    {
                        pending_tool_use_ids.push(id);
                    }
                }
                b"tool_result" => parts.items.extend(tool_result_part(block, names, &tool_names)),
                b"image" => image_block(block, &original, &mut parts, drops),
                kind @ (b"document" | b"container_upload") => document_block(kind, block, &original, &mut parts, drops),
                _ => {}
            }
        }
        finish_turn(role, &original, parts, drops, &mut contents);
    }
    contents
}

/// The turn of a message without blocks to walk: a system reminder or a string body.
fn plain_turn(role: &[u8], system_like: bool, body: &Res<'_>) -> Option<Vec<u8>> {
    if system_like {
        let text = claude_message_system_reminder_text(body)?;
        let mut part = b"{}".to_vec();
        gj::set_str(&mut part, "text", text);
        return Some(content(role, &[part]));
    }
    if body.kind != Kind::String {
        return None;
    }
    let mut part = b"{}".to_vec();
    if !body.s.is_empty() {
        gj::set_str(&mut part, "text", &body.s);
    }
    Some(content(role, &[part]))
}

fn text_block(block: &Res<'_>, parts: &mut Parts) {
    let prompt = block.get("text").bytes();
    if prompt.is_empty() {
        return;
    }
    let mut part = b"{}".to_vec();
    gj::set_str(&mut part, "text", &prompt);
    if !parts.pending.is_empty() {
        if parts.pending_targets(TEXT) {
            gj::set_str(&mut part, "thoughtSignature", &parts.pending);
        } else {
            let pending = parts.pending.clone();
            parts.carrier(&pending);
        }
        parts.clear_pending();
    }
    parts.items.push(part);
}

/// Adds the function call of a `tool_use` block and returns its id; `None` when the
/// block's input gives no call. Its name is remembered either way.
fn tool_use_block(
    model: &str,
    block: &Res<'_>,
    names: &HashMap<Vec<u8>, Vec<u8>>,
    tool_names: &mut HashMap<Vec<u8>, Vec<u8>>,
    parts: &mut Parts,
) -> Option<Vec<u8>> {
    let original_name = block.get("name").bytes().into_owned();
    let name = map_sanitized_function_name(names, &original_name);
    let id = block.get("id").bytes().into_owned();
    if !id.is_empty() && !original_name.is_empty() {
        tool_names.insert(id.clone(), original_name);
    }
    let args = tool_use_args(&block.get("input"));
    if args.is_empty() {
        return None;
    }
    let mut part = b"{}".to_vec();
    let mut signature = tool_use_signature(model, block);
    if !parts.pending.is_empty() {
        if parts.pending_targets(FUNCTION)
            && (signature.is_empty()
                || signature == crate::signature::GEMINI_SKIP_THOUGHT_SIGNATURE_VALIDATOR.as_bytes())
        {
            signature = parts.pending.clone();
        } else {
            let pending = parts.pending.clone();
            parts.carrier(&pending);
        }
        parts.clear_pending();
    }
    if !signature.is_empty() {
        gj::set_str(&mut part, "thoughtSignature", &signature);
    }
    if !id.is_empty() {
        gj::set_str(&mut part, "functionCall.id", &id);
    }
    gj::set_str(&mut part, "functionCall.name", &name);
    gj::set_raw(&mut part, "functionCall.args", &args);
    parts.items.push(part);
    Some(id)
}

fn image_block(block: &Res<'_>, original: &[u8], parts: &mut Parts, drops: &mut UserTurnDrops) {
    let source = block.get("source");
    if let Some(part) = image_part(&source) {
        parts.items.push(part);
    } else if original == b"user" {
        drops.drop_part("image");
    }
}

fn document_block(kind: &[u8], block: &Res<'_>, original: &[u8], parts: &mut Parts, drops: &mut UserTurnDrops) {
    let source = block.get("source");
    let sendable = match source.get("type").bytes().as_ref() {
        b"text" if kind == b"document" => {
            let data = source.get("data");
            let mut sendable = false;
            if data.kind == Kind::String {
                for field in [block.get("title"), block.get("context"), data] {
                    sendable |= append_document_text(&field, &mut parts.items);
                }
            }
            sendable
        }
        b"content" if kind == b"document" => document_content(&source.get("content"), &mut parts.items),
        ty => {
            let part = match ty {
                b"url" if kind == b"document" => url_part(&source, false),
                b"base64" => base64_inline_data(&source),
                _ => None,
            };
            let sendable = part.is_some();
            parts.items.extend(part);
            sendable
        }
    };
    if original == b"user" && !sendable {
        drops.drop_part(&String::from_utf8_lossy(kind));
    }
}

fn append_document_text(text: &Res<'_>, parts: &mut Vec<Vec<u8>>) -> bool {
    if text.kind != Kind::String || text.s.is_empty() {
        return false;
    }
    parts.push(text_part(&text.s));
    !trim_space(&text.s).is_empty()
}

fn document_content(body: &Res<'_>, parts: &mut Vec<Vec<u8>>) -> bool {
    if !body.is_array() {
        return append_document_text(body, parts);
    }
    let mut sendable = false;
    for item in body.array() {
        match item.get("type").bytes().as_ref() {
            b"text" => sendable |= append_document_text(&item.get("text"), parts),
            b"image" => {
                if let Some(part) = image_part(&item.get("source")) {
                    parts.push(part);
                    sendable = true;
                }
            }
            _ => {}
        }
    }
    sendable
}

/// Ends a message's turn: places a signature still waiting, counts what a user turn
/// sends and appends the turn if it has parts.
fn finish_turn(role: &[u8], original: &[u8], mut parts: Parts, drops: &mut UserTurnDrops, contents: &mut Vec<Vec<u8>>) {
    if !parts.pending.is_empty() {
        let pending = std::mem::take(&mut parts.pending);
        parts.carrier(&pending);
    }
    if original == b"user" {
        // Whitespace-only text is forwarded but never keeps an emptied turn alive.
        drops.end_turn(parts.items.iter().filter(|p| gemini_part_is_sendable(p)).count());
    }
    if parts.items.is_empty() {
        return;
    }
    let mut turn = content(role, &parts.items);
    if role == b"model" && parts.items.len() > 1 {
        reorder_model_parts(&mut turn, &parts.items);
    }
    contents.push(turn);
}
