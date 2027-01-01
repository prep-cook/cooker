//! DeepSeek refuses a tool call in the history whose reasoning is not passed back.

use crate::json::{self, Kind};
use std::borrow::Cow;

const CHAT_EFFORT: &str = "reasoning_effort";
const NESTED_EFFORT: &str = "reasoning.effort";

pub(super) fn chat_history(mut body: Vec<u8>) -> Vec<u8> {
    let effort = json::get(&body, CHAT_EFFORT);
    if effort.str() == "none" || effort.kind != Kind::String && json::get(&body, NESTED_EFFORT).str() == "none" {
        return body;
    }
    let input = json::get(&body, "messages");
    let mut messages = Vec::new();
    let mut changed = false;
    for message in json::array_items(input.raw()) {
        let calls = json::get(message, "tool_calls");
        if json::get(message, "role").str() == "assistant"
            && json::array_items(calls.raw()).next().is_some()
            && json::get(message, "reasoning_content").kind != Kind::String
        {
            let mut message = message.to_vec();
            json::set_str(&mut message, "reasoning_content", "");
            messages.push(Cow::Owned(message));
            changed = true;
        } else {
            messages.push(Cow::Borrowed(message));
        }
    }
    if changed {
        let messages = json::join(&messages);
        json::set_raw(&mut body, "messages", messages);
    }
    body
}

/// The Responses endpoint takes only text that is not empty.
const BLANK_REASONING: &[u8] = br#"{"type":"reasoning","summary":[],"content":[{"type":"reasoning_text","text":" "}]}"#;

/// Reasoning counts only when it stands before the first message or call of its turn;
/// parallel calls share it.
pub(super) fn responses_history(mut body: Vec<u8>) -> Vec<u8> {
    if json::get(&body, NESTED_EFFORT).str() == "none" {
        return body;
    }
    let input = json::get(&body, "input");
    let mut items = Vec::new();
    let (mut turn, mut spoken, mut reasoned, mut changed) = (0, false, false, false);
    for item in json::array_items(input.raw()) {
        let kind = json::get(item, "type").str();
        let call = matches!(kind.as_ref(), "function_call" | "custom_tool_call");
        if kind == "reasoning" {
            reasoned |= !spoken && has_reasoning_text(item);
        } else if call || json::get(item, "role").str() == "assistant" {
            spoken = true;
        } else {
            (turn, spoken, reasoned) = (items.len() + 1, false, false);
        }
        if call && !reasoned {
            items.insert(turn, BLANK_REASONING);
            (reasoned, changed) = (true, true);
        }
        items.push(item);
    }
    if changed {
        let input = json::join(&items);
        json::set_raw(&mut body, "input", input);
    }
    body
}

fn has_reasoning_text(item: &[u8]) -> bool {
    let content = json::get(item, "content");
    json::array_items(content.raw())
        .any(|part| json::get(part, "type").str() == "reasoning_text" && !json::get(part, "text").str().is_empty())
}
