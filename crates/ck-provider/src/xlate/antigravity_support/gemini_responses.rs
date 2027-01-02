//! Steps of the Responses to Gemini request conversion the Antigravity translators use.

use crate::codec::responses::request::PROVEN;
use crate::json::{self as gj, Kind, Res};
use crate::signature::GEMINI_SKIP_THOUGHT_SIGNATURE_VALIDATOR;
use crate::signature::{self as sig, BlockKind, Provider};
use crate::xlate::antigravity_support::claude_responses::{
    extract_call_id, normalize_tool_call_outputs, qualify_namespace_name,
};
use crate::xlate::antigravity_support::gemini_chat_request::{content_node as content, text_part};
use crate::xlate::antigravity_support::gemini_gemini::{set_function_response_raw, set_function_response_result};
use crate::xlate::common::{
    UserTurnDrops, file_ext, go_lower, normalize_openai_file_data, sanitize_function_name, trim_space,
};
use crate::xlate::gemini_web_search as ws;
use crate::xlate::responses_tools::{
    client_tool_search_name, gemini_function_declarations, is_client_tool_search_item, map_sanitized_function_name,
    tool_choice_to_gemini,
};
use base64::Engine as _;
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};

mod carrier;
mod contents;
mod items;
mod media;
mod pending;
mod reasoning;
mod tool_search;

use carrier::*;
pub(crate) use carrier::{
    ANY, FUNCTION, NEXT, PREVIOUS, STANDALONE, TEXT, encode_carrier, go_base64, go_base64_decode,
};
pub(crate) use contents::merge_adjacent_user_contents;
use contents::*;
use items::*;
pub(crate) use media::http_file_part;
use media::*;
use pending::Pending;
pub(crate) use reasoning::cache_text_signatures;
use reasoning::*;
use tool_search::*;

/// Per function call part, in output order, the `_ck_proven` identity of its signature's item.
pub(crate) type CallSources = Vec<Option<Vec<u8>>>;

/// [`convert`], with the `_ck_proven` identity of the reasoning item each function call part
/// takes its signature from, one entry per part in output order (`None`: no proven item). The
/// identity follows the call occurrence through the pairing, so calls sharing a call ID keep
/// their own items.
pub(crate) fn convert_with_sources(model: &str, raw: &[u8]) -> Result<(Vec<u8>, CallSources), crate::xlate::Error> {
    let mut sources = vec![];
    let mut drops = UserTurnDrops::default();
    let mut native = sig::provider_from_model_name(model) == Provider::Gemini;
    let mut out = br#"{"contents":[]}"#.to_vec();
    let root = gj::parse(raw);

    let (declarations, forward, _) = gemini_function_declarations(&root);
    set_tools(&mut out, model, &root, &declarations, &forward);

    let mut system_parts: Vec<Vec<u8>> = vec![];
    let instructions = root.get("instructions");
    if instructions.kind != Kind::Null {
        system_parts.push(text_part(&instructions.bytes()));
    }

    let input = root.get("input");
    if input.is_array() {
        let items = normalize_tool_search_items(input.array(), &forward);
        let restored = restore_text_signatures(model, &items);
        let (items, has_carrier) = normalize_carriers(&restored);
        native |= has_carrier;
        let items = normalize_tool_call_outputs(items);
        let items = pair_reasoning_with_function_calls(&items);
        let mut contents = convert_items(&items, native, &forward, &mut system_parts, &mut drops, &mut sources);
        contents = coalesce_model_contents(contents);
        contents = merge_adjacent_user_contents(contents);
        gj::set_items(&mut out, "contents", &contents);
    } else if input.kind == Kind::String {
        gj::set_items(&mut out, "contents", &[content("user", &[text_part(&input.s)])]);
    }
    if !system_parts.is_empty() {
        let mut system = br#"{"parts":[]}"#.to_vec();
        gj::set_raw(&mut system, "parts", gj::join(&system_parts));
        gj::set_raw(&mut out, "systemInstruction", system);
    }

    set_generation_config(&mut out, &root);

    let mut result =
        crate::xlate::antigravity_support::gemini_gemini::attach_default_safety_settings(out, "safetySettings");
    if native {
        result = sig::sanitize_gemini_request_thought_signatures(&result, "contents");
    }
    let result = strip_trailing_model_prefill(result);
    drops.result().map(|()| (result, sources))
}

/// The `tools` of the request, with `toolConfig` when functions are declared.
fn set_tools(
    out: &mut Vec<u8>,
    model: &str,
    root: &Res<'_>,
    declarations: &[Vec<u8>],
    forward: &HashMap<Vec<u8>, Vec<u8>>,
) {
    let mut tool_blocks = vec![];
    if ws::has_web_search_tool(root) && ws::model_supports_web_search(model) && ws::allows_web_search_tool_choice(root)
    {
        let mut block = br#"{"googleSearch":{}}"#.to_vec();
        let domains = ws::allowed_domains(root);
        if !domains.is_empty() {
            gj::set_raw(&mut block, "googleSearch.includedDomains", gj::quote_all(&domains));
        }
        tool_blocks.push(block);
    }
    if !declarations.is_empty() {
        let mut block = br#"{"functionDeclarations":[]}"#.to_vec();
        gj::set_raw(&mut block, "functionDeclarations", gj::join(declarations));
        tool_blocks.push(block);
    }
    if !tool_blocks.is_empty() {
        gj::set_raw(out, "tools", gj::join(&tool_blocks));
    }
    if !declarations.is_empty() {
        let choice = root.get("tool_choice");
        if choice.exists()
            && let Some(config) = tool_choice_to_gemini(&choice, forward)
        {
            gj::set_raw(out, "toolConfig.functionCallingConfig", config);
        }
    }
}

/// The `generationConfig` of the request: limits, sampling, stops, text format and effort.
fn set_generation_config(out: &mut Vec<u8>, root: &Res<'_>) {
    let max_output = root.get("max_output_tokens");
    if max_output.kind != Kind::Null {
        let mut config = br#"{"maxOutputTokens":0}"#.to_vec();
        gj::set_int(&mut config, "maxOutputTokens", max_output.int());
        gj::set_raw(out, "generationConfig", config);
    }
    let temperature = root.get("temperature");
    if temperature.kind != Kind::Null {
        gj::set_f64(out, "generationConfig.temperature", temperature.float());
    }
    let top_p = root.get("top_p");
    if top_p.kind != Kind::Null {
        gj::set_f64(out, "generationConfig.topP", top_p.float());
    }
    let stop = root.get("stop_sequences");
    if stop.is_array() {
        let mut sequences: Vec<Vec<u8>> = vec![];
        stop.each(|_, s| {
            sequences.push(s.bytes().into_owned());
            true
        });
        if sequences.is_empty() {
            // json.Marshal of a nil []string.
            gj::set_raw(out, "generationConfig.stopSequences", b"null");
        } else {
            gj::set_strs(out, "generationConfig.stopSequences", &sequences);
        }
    }
    apply_text_format(out, root);

    let effort = root.get("reasoning.effort");
    if effort.exists() {
        let effort = go_lower(trim_space(&effort.bytes()));
        if effort == b"auto" {
            gj::set_int(out, "generationConfig.thinkingConfig.thinkingBudget", -1);
        } else if !effort.is_empty() {
            gj::set_str(out, "generationConfig.thinkingConfig.thinkingLevel", &effort);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_responses_settings_are_omitted_but_zero_and_instructions_survive() {
        let raw = br#"{"input":"hello","instructions":null,"max_output_tokens":null,"temperature":null,"top_p":null}"#;
        let (out, _) = convert_with_sources("gemini-3-flash", raw).unwrap();
        assert!(!gj::get(&out, "systemInstruction").exists());
        assert!(!gj::get(&out, "generationConfig").exists());

        let raw = br#"{"input":"hello","instructions":"Be concise","max_output_tokens":0,"temperature":0,"top_p":0}"#;
        let (out, _) = convert_with_sources("gemini-3-flash", raw).unwrap();
        assert_eq!(gj::get(&out, "systemInstruction.parts.0.text").str(), "Be concise");
        for field in ["maxOutputTokens", "temperature", "topP"] {
            assert_eq!(gj::get(&out, &format!("generationConfig.{field}")).raw.as_ref(), b"0");
        }
    }
}
