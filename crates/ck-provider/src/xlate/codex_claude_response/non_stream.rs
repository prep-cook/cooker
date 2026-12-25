//! The buffered Codex response as a Claude message.

use super::*;

fn text_of(part: &Res<'_>) -> Vec<u8> {
    let text = part.get("text");
    if text.exists() {
        text.bytes().into_owned()
    } else {
        part.bytes().into_owned()
    }
}

/// Concatenated `text` of an array (or the value itself).
fn joined_text(value: &Res<'_>) -> Vec<u8> {
    let mut out = vec![];
    if value.is_array() {
        value.each(|_, part| {
            out.extend_from_slice(&text_of(&part));
            true
        });
    } else {
        out.extend_from_slice(&value.bytes());
    }
    out
}

/// ConvertCodexResponseToClaudeNonStream.
pub fn non_stream(ctx: &ResponseCtx<'_>, body: &[u8]) -> Result<Vec<u8>, Error> {
    let names = short_to_original(ctx.original_request);
    let root = gj::parse(body);
    let kind = root.get("type").bytes();
    if kind.as_ref() != b"response.completed" && kind.as_ref() != b"response.incomplete" {
        return Ok(vec![]);
    }
    let response = root.get("response");
    if !response.exists() {
        return Ok(vec![]);
    }
    let mut out = br#"{"id":"","type":"message","role":"assistant","model":"","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":0,"output_tokens":0}}"#.to_vec();
    gj::set_str(&mut out, "id", response.get("id").bytes());
    gj::set_str(&mut out, "model", response.get("model").bytes());
    set_usage(&mut out, &response.get("usage"));

    let mut has_tool_call = false;
    let mut seen_searches: HashSet<Vec<u8>> = HashSet::new();
    let mut blocks: Vec<Vec<u8>> = vec![];
    let output = response.get("output");
    if output.is_array() {
        output.each(|_, item| {
            match item.get("type").bytes().as_ref() {
                b"reasoning" => {
                    let signature = item.get("encrypted_content").bytes().into_owned();
                    let thinking = reasoning_item_text(&item);
                    if !thinking.is_empty() || !signature.is_empty() {
                        let mut block = br#"{"type":"thinking","thinking":""}"#.to_vec();
                        gj::set_str(&mut block, "thinking", &thinking);
                        if !signature.is_empty() {
                            gj::set_str(&mut block, "signature", &signature);
                        }
                        blocks.push(block);
                    }
                }
                b"message" => {
                    let content = item.get("content");
                    let mut add_text = |text: &[u8]| {
                        if !text.is_empty() {
                            let mut block = br#"{"type":"text","text":""}"#.to_vec();
                            gj::set_str(&mut block, "text", text);
                            blocks.push(block);
                        }
                    };
                    if content.is_array() {
                        content.each(|_, part| {
                            if part.get("type").bytes().as_ref() == b"output_text" {
                                add_text(&part.get("text").bytes());
                            }
                            true
                        });
                    } else if content.exists() {
                        add_text(&content.bytes());
                    }
                }
                b"web_search_call" => web_search_blocks(&mut blocks, &item, &mut seen_searches),
                b"function_call" => {
                    has_tool_call = true;
                    let name = item.get("name").bytes().into_owned();
                    let name = names.get(&name).cloned().unwrap_or(name);
                    let mut block = br#"{"type":"tool_use","id":"","name":"","input":{}}"#.to_vec();
                    gj::set_str(
                        &mut block,
                        "id",
                        shorten_call_id(&sanitize_claude_tool_id(&item.get("call_id").bytes())),
                    );
                    gj::set_str(&mut block, "name", &name);
                    let arguments = item.get("arguments").bytes();
                    let mut input: Vec<u8> = b"{}".to_vec();
                    if !arguments.is_empty() && gj::valid(&arguments) {
                        let parsed = gj::parse(&arguments);
                        if parsed.is_object() {
                            input = parsed.raw.to_vec();
                        }
                    }
                    gj::set_raw(&mut block, "input", &input);
                    blocks.push(block);
                }
                _ => {}
            }
            true
        });
    }
    gj::set_items(&mut out, "content", &blocks);
    gj::set_str(
        &mut out,
        "stop_reason",
        map_stop_reason(&stop_reason(&response), has_tool_call),
    );
    set_stop_sequence(&mut out, "stop_sequence", &response);
    Ok(out)
}

/// extractCodexReasoningItemText: the summary text, else the content text.
pub(super) fn reasoning_item_text(item: &Res<'_>) -> Vec<u8> {
    let summary = item.get("summary");
    let thinking = if summary.exists() {
        joined_text(&summary)
    } else {
        vec![]
    };
    if !thinking.is_empty() {
        return thinking;
    }
    let content = item.get("content");
    if content.exists() {
        joined_text(&content)
    } else {
        vec![]
    }
}
