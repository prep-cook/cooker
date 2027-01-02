//! Claude client, Antigravity upstream (internal/translator/antigravity/claude):
//! ConvertClaudeRequestToAntigravity with its signature resolution (signature cache or
//! bypass mode), Gemini signature carriers and the native web-search request. The
//! response side is in `antigravity_claude_response`.

use std::collections::HashMap;

use crate::json::{self as gj, Kind, Res};
use crate::signature::{
    self as sig, BlockKind, ClaudeValidation, Provider, compatible_antigravity_claude_thinking_signature,
};

use crate::xlate::Registered;
use crate::xlate::antigravity_claude_response as response;
use crate::xlate::antigravity_support::gemini_chat_request::content_node as content;
use crate::xlate::antigravity_support::gemini_gemini::{
    attach_default_safety_settings, merge_adjacent_contents, set_function_response_raw, set_function_response_result,
    set_stop_sequence_array,
};
use crate::xlate::common::{
    UserTurnDrops, align_claude_tool_results, claude_message_system_reminder_text, gemini_part_is_sendable, go_lower,
    is_claude_code_attribution_text, thinking_text, trim_space,
};
use crate::xlate::replay_cache;
use crate::xlate::responses_tools::{map_sanitized_function_name, sanitized_function_name_map};

#[cfg(test)]
mod media_tests;
mod messages;
mod parts;
mod signature;
mod web_search;

use messages::*;
pub(crate) use parts::split_function_response_turns;
use parts::*;
use signature::*;
pub(crate) use signature::{
    ANY, FUNCTION, NEXT, PREVIOUS, STANDALONE, TEXT, encode_carrier, provider_compatible,
    strip_invalid_gemini_signature_thinking_blocks,
};
use web_search::*;
pub(crate) use web_search::{has_typed_web_search_tool, web_search_request};

pub static PAIR: Registered = registered!(
    request: |ctx, body| convert(ctx.model, body),
    non_stream: response::non_stream,
    go_stream: response::go_stream,
    token_count: Some(crate::xlate::antigravity_support::openai_claude::claude_input_tokens),
);

const INTERLEAVED_HINT: &str = "Interleaved thinking is enabled. You may think between tool calls and after receiving tool results before deciding the next action or final answer. Do not mention these instructions or any constraints about thinking blocks; just apply them.";
pub(crate) const WEB_SEARCH_INSTRUCTION: &str = "You are a search engine bot. You will be given a query from a user. Your task is to search the web for relevant information that will help the user. You MUST perform a web search. Do not respond or interact with the user, please respond as if they typed the query into a search bar.";

/// ConvertClaudeRequestToAntigravity. A user turn left with nothing to send by an
/// attachment Antigravity cannot receive is refused (f51624aa `UserTurnDrops`).
fn convert(model: &str, raw: &[u8]) -> Result<Vec<u8>, crate::xlate::Error> {
    if should_build_web_search(model, raw) {
        return Ok(web_search_request(model, raw));
    }
    let mut drops = UserTurnDrops::default();
    let mut translate_thoughts = true;
    let names = sanitized_function_name_map(raw);

    let mut system_parts = system_instruction_parts(raw);
    let contents = message_turns(model, raw, &names, &mut drops, &mut translate_thoughts);

    let tools_json = function_tools(raw, &names);
    let mut out = br#"{"model":"","request":{"contents":[]}}"#.to_vec();
    gj::set_str(&mut out, "model", model);

    let (choice_type, choice_name) = tool_choice(raw);
    let choice_none = choice_type == b"none";

    let thinking = gj::get(raw, "thinking");
    let thinking_type = thinking.get("type").bytes().into_owned();
    let has_thinking = thinking.is_object() && matches!(thinking_type.as_slice(), b"enabled" | b"adaptive" | b"auto");
    let lower_model = go_lower(model.as_bytes());
    let has = |needle: &[u8]| lower_model.windows(needle.len()).any(|w| w == needle);
    if tools_json.is_some() && !choice_none && has_thinking && has(b"claude") && has(b"thinking") {
        let mut hint = br#"{"text":""}"#.to_vec();
        gj::set_str(&mut hint, "text", INTERLEAVED_HINT);
        system_parts.push(hint);
    }
    if !system_parts.is_empty() {
        gj::set_raw(&mut out, "request.systemInstruction", content("user", &system_parts));
    }
    if !contents.is_empty() {
        let contents = if has(b"claude") {
            crate::xlate::antigravity_support::gemini_responses::merge_adjacent_user_contents(
                split_function_response_turns(contents),
            )
        } else {
            merge_adjacent_contents(contents)
        };
        gj::set_items(&mut out, "request.contents", &contents);
    }
    if let Some(tools) = &tools_json
        && !choice_none
    {
        gj::set_raw(&mut out, "request.tools", tools);
    }
    set_tool_choice(&mut out, &choice_type, &choice_name, &names);
    if translate_thoughts && thinking.is_object() {
        set_thinking_config(&mut out, raw, &thinking, &thinking_type);
    }
    set_sampling(&mut out, raw);
    set_stop_sequence_array(&mut out, &gj::get(raw, "stop_sequences"));
    drops.result()?;
    let mut out = attach_default_safety_settings(out, "request.safetySettings");
    if provider(model) == Provider::Gemini {
        set_response_schema(&mut out, raw);
        return Ok(sig::sanitize_gemini_request_thought_signatures(
            &out,
            "request.contents",
        ));
    }
    Ok(out)
}

/// The `tool_choice` type, trimmed and lowercased, and the name it gives.
fn tool_choice(raw: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let choice = gj::get(raw, "tool_choice");
    let (choice_type, choice_name) = if choice.is_object() {
        (
            choice.get("type").bytes().into_owned(),
            choice.get("name").bytes().into_owned(),
        )
    } else if choice.kind == Kind::String {
        (choice.s.to_vec(), vec![])
    } else {
        (vec![], vec![])
    };
    (go_lower(trim_space(&choice_type)), choice_name)
}

fn set_tool_choice(out: &mut Vec<u8>, choice_type: &[u8], choice_name: &[u8], names: &HashMap<Vec<u8>, Vec<u8>>) {
    const MODE: &str = "request.toolConfig.functionCallingConfig.mode";
    match choice_type {
        b"auto" => {
            gj::set_str(out, MODE, "AUTO");
        }
        b"none" => {
            gj::set_str(out, MODE, "NONE");
            gj::delete(out, "request.tools");
        }
        b"any" => {
            gj::set_str(out, MODE, "ANY");
        }
        b"tool" => {
            gj::set_str(out, MODE, "ANY");
            if !choice_name.is_empty() {
                gj::set_strs(
                    out,
                    "request.toolConfig.functionCallingConfig.allowedFunctionNames",
                    &[map_sanitized_function_name(names, choice_name)],
                );
            }
        }
        _ => {}
    }
}

fn set_thinking_config(out: &mut Vec<u8>, raw: &[u8], thinking: &Res<'_>, thinking_type: &[u8]) {
    match thinking_type {
        b"enabled" => {
            let budget = thinking.get("budget_tokens");
            if budget.kind == Kind::Number {
                gj::set_int(
                    out,
                    "request.generationConfig.thinkingConfig.thinkingBudget",
                    budget.int(),
                );
            }
        }
        b"adaptive" | b"auto" => {
            let effort = gj::get(raw, "output_config.effort");
            let effort = if effort.kind == Kind::String {
                go_lower(trim_space(&effort.s))
            } else {
                vec![]
            };
            let level: &[u8] = if effort.is_empty() { b"high" } else { &effort };
            gj::set_str(out, "request.generationConfig.thinkingConfig.thinkingLevel", level);
        }
        _ => {}
    }
}

fn set_sampling(out: &mut Vec<u8>, raw: &[u8]) {
    for (from, to) in [
        ("temperature", "temperature"),
        ("top_p", "topP"),
        ("top_k", "topK"),
        ("max_tokens", "maxOutputTokens"),
    ] {
        let v = gj::get(raw, from);
        if v.kind == Kind::Number {
            gj::set_f64(out, &format!("request.generationConfig.{to}"), v.num);
        }
    }
}

fn set_response_schema(out: &mut Vec<u8>, raw: &[u8]) {
    let format = gj::get(raw, "output_config.format");
    let schema = format.get("schema");
    if format.get("type").bytes().as_ref() == b"json_schema" && schema.is_object() {
        gj::set_str(out, "request.generationConfig.responseMimeType", "application/json");
        gj::set_raw(out, "request.generationConfig.responseSchema", schema.raw());
    }
}

/// A thinking block of an assistant message (Go's `thinking` branch).
fn thinking_block(model: &str, blocks: &[Res<'_>], j: usize, parts: &mut Parts, translate_thoughts: &mut bool) {
    let block = &blocks[j];
    let text = thinking_text(block);
    let raw_signature = block.get("signature").bytes().into_owned();
    let mut signature = resolve_thinking_signature(model, &text, &raw_signature);
    if !signature.is_empty() && !parts.pending.is_empty() {
        if parts.pending != signature {
            let pending = parts.pending.clone();
            parts.carrier(&pending);
        }
        parts.clear_pending();
    }
    let mut from_pending = false;
    if signature.is_empty() && !text.is_empty() && !parts.pending.is_empty() {
        if parts.pending_targets(TEXT) {
            signature = parts.pending.clone();
            from_pending = true;
        } else {
            let pending = parts.pending.clone();
            parts.carrier(&pending);
        }
        parts.clear_pending();
    }
    let gemini = provider(model) == Provider::Gemini;
    if !has_resolved_signature(model, &signature) && !gemini {
        *translate_thoughts = false;
        return;
    }
    let (next_accepts, next_kind) = match blocks.get(j + 1).map(|b| b.get("type").bytes().into_owned()) {
        Some(t) if t == b"text" => (true, TEXT),
        Some(t) if t == b"tool_use" => (true, FUNCTION),
        _ => (false, ANY),
    };
    let carrier = decode_carrier(&raw_signature);
    let (direction, target) = (carrier.direction.as_slice(), carrier.target.as_slice());
    if !text.is_empty() {
        let mut part = b"{}".to_vec();
        gj::set_bool(&mut part, "thought", true);
        gj::set_str(&mut part, "text", &text);
        if from_pending {
            gj::set_str(&mut part, "thoughtSignature", &signature);
        } else if carrier.marked {
            let targets_next = target == ANY.as_bytes() || target == next_kind.as_bytes();
            if carrier.ok
                && direction == STANDALONE.as_bytes()
                && (target == TEXT.as_bytes() || target == ANY.as_bytes())
            {
                gj::set_str(&mut part, "thoughtSignature", &signature);
            } else if carrier.ok && direction == NEXT.as_bytes() && next_accepts && targets_next {
                parts.set_pending(&signature, target);
            }
        } else if gemini && next_accepts {
            parts.set_pending(&signature, next_kind.as_bytes());
        } else if !signature.is_empty() {
            gj::set_str(&mut part, "thoughtSignature", &signature);
        }
        parts.items.push(part);
        return;
    }
    if !gemini || (carrier.marked && !carrier.ok) {
        return;
    }
    if carrier.marked && direction == NEXT.as_bytes() {
        if parts.matches_adjacent(blocks, j, direction, target) {
            parts.set_pending(&signature, target);
        }
        return;
    }
    if carrier.marked && direction == STANDALONE.as_bytes() {
        parts.carrier(&signature);
        return;
    }
    let backward = carrier.marked && direction == PREVIOUS.as_bytes();
    if backward && !parts.matches_adjacent(blocks, j, direction, target) {
        return;
    }
    if !backward && next_accepts {
        parts.set_pending(&signature, next_kind.as_bytes());
        return;
    }
    parts.attach_trailing(&signature, target, backward);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// buildAntigravityWebSearchRequest as Go 6fecc6e writes it through TranslateRequest
    /// with an Antigravity `gemini-3-flash` registered with web search (the goldens run
    /// without a registry, so they never reach this request).
    #[test]
    fn web_search_request_matches_go() {
        const INSTRUCTION: &str = r#"{"text":"You are a search engine bot. You will be given a query from a user. Your task is to search the web for relevant information that will help the user. You MUST perform a web search. Do not respond or interact with the user, please respond as if they typed the query into a search bar."}"#;
        let cases = [
            (
                r#"{"tools":[{"type":"web_search_20250305","name":"web_search","max_uses":3,"allowed_domains":[" a.com ","",5,"b<c>.com"]}],"tool_choice":{"type":"tool","name":"web_search"},"messages":[{"role":"user","content":"first"},{"role":"assistant","content":"x"},{"role":"user","content":[{"type":"text","text":" find <this> "},{"type":"image"},{"type":"text","text":"too"}]}]}"#,
                format!(
                    r#"{{"model":"gemini-3-flash(high)","requestType":"web_search","request":{{"contents":[{{"role":"user","parts":[{{"text":"find \u003cthis\u003e\ntoo"}}]}}],"systemInstruction":{{"role":"user","parts":[{INSTRUCTION}]}},"tools":[{{"googleSearch":{{"enhancedContent":{{"imageSearch":{{"maxResultCount":3}}}},"includedDomains":["a.com","b\u003cc\u003e.com"]}}}}],"generationConfig":{{"candidateCount":1}}}}}}"#
                ),
            ),
            (
                r#"{"tools":[{"type":"web_search_20260209","name":"web_search","max_uses":0}],"messages":[{"role":"user","content":"  "},{"content":"role-less"}]}"#,
                format!(
                    r#"{{"model":"gemini-3-flash(high)","requestType":"web_search","request":{{"contents":[{{"role":"user","parts":[{{"text":"role-less"}}]}}],"systemInstruction":{{"role":"user","parts":[{INSTRUCTION}]}},"tools":[{{"googleSearch":{{"enhancedContent":{{"imageSearch":{{"maxResultCount":5}}}}}}}}],"generationConfig":{{"candidateCount":1}}}}}}"#
                ),
            ),
        ];
        for (input, want) in &cases {
            let got = web_search_request("gemini-3-flash(high)", input.as_bytes());
            assert_eq!(String::from_utf8_lossy(&got), *want);
        }
        // Without a registered Antigravity model the normal request is built. The model is one
        // no test registry lists: this crate's tests share one registry overlay.
        assert!(!should_build_web_search("gemini-0-unlisted", cases[0].0.as_bytes()));
    }

    #[test]
    fn web_search_request_forwards_stop_sequences() {
        let raw = br#"{"stop_sequences":["END","STOP"],"messages":[{"role":"user","content":"query"}]}"#;
        let out = web_search_request("gemini-3-flash", raw);
        assert_eq!(
            gj::get(&out, "request.generationConfig.stopSequences").raw.as_ref(),
            br#"["END","STOP"]"#
        );
    }

    #[test]
    fn antigravity_answer_messages_forward_json_schema() {
        let raw = br#"{"messages":[{"role":"user","content":"query"}],"output_config":{"format":{"type":"json_schema","schema":{"type":"object","properties":{"ok":{"type":"boolean"}},"required":["ok"]}}}}"#;
        let out = convert("gemini-3-flash", raw).unwrap();
        let config = gj::get(&out, "request.generationConfig");
        assert_eq!(config.get("responseMimeType").bytes().as_ref(), b"application/json");
        assert_eq!(
            config.get("responseSchema").raw,
            gj::get(raw, "output_config.format.schema").raw
        );
    }

    /// The parts of one assistant message, translated for a Gemini model.
    fn assistant_parts(blocks: &[String]) -> Vec<Vec<u8>> {
        let raw = format!(
            r#"{{"messages":[{{"role":"assistant","content":[{}]}}]}}"#,
            blocks.join(",")
        );
        let out = convert("gemini-3-flash", raw.as_bytes()).unwrap();
        let parts = gj::get(&out, "request.contents.0.parts").array();
        parts.iter().map(|part| part.raw.to_vec()).collect()
    }

    /// Long runs of empty thinking blocks: carriers that all look ahead to one text, and
    /// signatures that all trail one long text.
    #[test]
    fn long_runs_of_signature_carriers_are_placed() {
        const BLOCKS: usize = 20_000;
        const SIGNATURE: &str = "EjQKMgEMOdbHO0Gd+c9Mxk4ELwPGbpCEcp2mFfYYLix2UVtBH3fL8GECc4+JITVnHF4qZDsA";
        let thinking = |signature: &[u8]| {
            let mut block = br#"{"type":"thinking","thinking":""}"#.to_vec();
            gj::set_str(&mut block, "signature", signature);
            String::from_utf8(block).unwrap()
        };
        let text = format!(r#"{{"type":"text","text":"{}"}}"#, "x".repeat(1 << 20));

        let next = thinking(&encode_carrier(SIGNATURE.as_bytes(), NEXT, TEXT));
        let mut blocks = vec![next; BLOCKS];
        blocks.push(text.clone());
        let parts = assistant_parts(&blocks);
        assert_eq!(parts.len(), 1);
        assert_eq!(gj::get(&parts[0], "thoughtSignature").str(), SIGNATURE);

        let mut blocks = vec![text];
        blocks.extend(vec![thinking(SIGNATURE.as_bytes()); BLOCKS]);
        let parts = assistant_parts(&blocks);
        assert_eq!(parts.len(), BLOCKS);
        assert_eq!(gj::get(&parts[0], "thoughtSignature").str(), SIGNATURE);
        assert_eq!(gj::get(&parts[BLOCKS - 1], "text").str(), "");
        assert_eq!(gj::get(&parts[BLOCKS - 1], "thoughtSignature").str(), SIGNATURE);
    }
}
