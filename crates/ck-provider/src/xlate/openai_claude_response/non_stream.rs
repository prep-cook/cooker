//! The buffered Chat completion as a Claude message.

use super::*;

/// convertOpenAINonStreamingToAnthropic: a whole chat completion seen on the stream path
/// of a non-streaming Claude request.
pub(super) fn stream_non_streaming(payload: &[u8]) -> Vec<u8> {
    let root = gj::parse(payload);
    let mut out = MESSAGE_TEMPLATE.to_vec();
    gj::set_str(&mut out, "id", root.get("id").bytes());
    gj::set_str(&mut out, "model", root.get("model").bytes());
    let choices = root.get("choices");
    if choices.is_array()
        && let Some(choice) = choices.array().into_iter().next()
    {
        let mut blocks: Vec<Vec<u8>> = reasoning_texts(&choice.get("message"))
            .iter()
            .filter(|t| !t.is_empty())
            .map(|t| text_block("thinking", t))
            .collect();
        let content = choice.get("message.content");
        if content.exists() && !content.bytes().is_empty() {
            blocks.push(text_block("text", &content.bytes()));
        }
        let calls = choice.get("message.tool_calls");
        if calls.is_array() {
            calls.each(|_, call| {
                blocks.push(tool_use_block(&call, None));
                true
            });
        }
        if !blocks.is_empty() {
            gj::set_items(&mut out, "content", &blocks);
        }
        let finish = choice.get("finish_reason");
        if finish.exists() {
            gj::set_str(&mut out, "stop_reason", stop_reason(&finish.bytes()));
        }
    }
    let usage = root.get("usage");
    if usage.exists() {
        set_usage(&mut out, "usage.", usage_tokens(&usage));
    }
    out
}

/// ConvertOpenAIResponseToClaudeNonStream.
pub fn non_stream(ctx: &ResponseCtx<'_>, body: &[u8]) -> Result<Vec<u8>, Error> {
    let root = gj::parse(body);
    let names = common::tool_name_map_from_claude_request(ctx.original_request);
    let mut out = MESSAGE_TEMPLATE.to_vec();
    gj::set_str(&mut out, "id", root.get("id").bytes());
    gj::set_str(&mut out, "model", root.get("model").bytes());
    let mut has_tool_call = false;
    let mut stop_set = false;
    let mut blocks: Vec<Vec<u8>> = vec![];
    let choices = root.get("choices");
    if choices.is_array()
        && let Some(choice) = choices.array().into_iter().next()
    {
        let finish = choice.get("finish_reason");
        if finish.exists() {
            gj::set_str(&mut out, "stop_reason", stop_reason(&finish.bytes()));
            stop_set = true;
        }
        let message = choice.get("message");
        if message.exists() {
            let content = message.get("content");
            if content.is_array() {
                let (mut text, mut thinking) = (vec![], vec![]);
                let flush = |blocks: &mut Vec<Vec<u8>>, buf: &mut Vec<u8>, kind: &str| {
                    if !buf.is_empty() {
                        blocks.push(text_block(kind, buf));
                        buf.clear();
                    }
                };
                for item in content.array() {
                    match item.get("type").bytes().as_ref() {
                        b"text" => {
                            flush(&mut blocks, &mut thinking, "thinking");
                            text.extend_from_slice(&item.get("text").bytes());
                        }
                        b"tool_calls" => {
                            flush(&mut blocks, &mut thinking, "thinking");
                            flush(&mut blocks, &mut text, "text");
                            let calls = item.get("tool_calls");
                            if calls.is_array() {
                                calls.each(|_, call| {
                                    has_tool_call = true;
                                    blocks.push(tool_use_block(&call, Some(&names)));
                                    true
                                });
                            }
                        }
                        b"reasoning" => {
                            flush(&mut blocks, &mut text, "text");
                            thinking.extend_from_slice(&item.get("text").bytes());
                        }
                        _ => {
                            flush(&mut blocks, &mut thinking, "thinking");
                            flush(&mut blocks, &mut text, "text");
                        }
                    }
                }
                flush(&mut blocks, &mut thinking, "thinking");
                flush(&mut blocks, &mut text, "text");
            } else if content.kind == Kind::String && !content.s.is_empty() {
                blocks.push(text_block("text", &content.s));
            }
            for text in reasoning_texts(&message) {
                if !text.is_empty() {
                    blocks.push(text_block("thinking", &text));
                }
            }
            let calls = message.get("tool_calls");
            if calls.is_array() {
                calls.each(|_, call| {
                    has_tool_call = true;
                    blocks.push(tool_use_block(&call, Some(&names)));
                    true
                });
            }
        }
    }
    if !blocks.is_empty() {
        gj::set_raw(&mut out, "content", gj::join(&blocks));
    }
    let usage = root.get("usage");
    if usage.exists() {
        set_usage(&mut out, "usage.", usage_tokens(&usage));
    }
    if !stop_set {
        gj::set_str(
            &mut out,
            "stop_reason",
            if has_tool_call { "tool_use" } else { "end_turn" },
        );
    }
    Ok(out)
}
