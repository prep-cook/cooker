//! OpenAI Chat Completions client, Antigravity upstream
//! (internal/translator/antigravity/openai/chat-completions): ConvertOpenAIRequestToAntigravity,
//! ConvertAntigravityResponseToOpenAI and its NonStream (which unwraps the envelope and
//! reuses the Gemini Chat non-stream converter).

use std::collections::{HashMap, HashSet};

use crate::json::{self as gj, Kind, Res};
use crate::xlate::antigravity_chat_response::{go_stream, non_stream};
use crate::xlate::antigravity_gemini::sanitize_claude_signatures;
use crate::xlate::antigravity_support::gemini_chat_request::{
    audio_mime, content_node, function_declaration, text_part,
};
use crate::xlate::antigravity_support::gemini_gemini::attach_default_safety_settings;
use crate::xlate::common::{
    UserTurnDrops, gemini_part_is_sendable, go_lower, normalize_openai_file_data, sanitize_claude_tool_id,
    system_reminder_text, trim_space,
};
use crate::xlate::responses_tools::{map_sanitized_function_name, sanitized_function_name_map};
use crate::xlate::{Error, Registered, thinking};

pub static PAIR: Registered = registered!(
    OpenAI -> Antigravity,
    request: |ctx, body| convert(ctx.model, body),
    non_stream: non_stream,
    go_stream: go_stream,
    token_count: None,
);

const SKIP_SIGNATURE: &str = "skip_thought_signature_validator";
const CONFIG: &str = "request.generationConfig";
const THINKING: &str = "request.generationConfig.thinkingConfig";
/// The bytes one request may add by giving a tool response to further calls that repeat its
/// ID. Clients repeat an ID a few times at most; unbounded, calls times response bytes
/// would exhaust memory.
const MAX_REPEATED_RESPONSE_BYTES: usize = 32 << 20;

// ---------------------------------------------------------------------------------------
// Request

/// antigravityOpenAIInlineDataPart: camelCase `mimeType`, or `mime_type` for audio.
fn inline_part(mime: &[u8], data: &[u8], snake: bool) -> Vec<u8> {
    let (mut part, path) = if snake {
        (
            br#"{"inlineData":{"mime_type":"","data":""}}"#.to_vec(),
            "inlineData.mime_type",
        )
    } else {
        (
            br#"{"inlineData":{"mimeType":"","data":""}}"#.to_vec(),
            "inlineData.mimeType",
        )
    };
    gj::set_str(&mut part, path, mime);
    gj::set_str(&mut part, "inlineData.data", data);
    part
}

/// A `data:<mime>;base64,<data>` URL sliced the way Go does: after five bytes, the text
/// before `;` is the MIME type and the text after the next seven bytes is the data.
fn data_url_part(url: &[u8]) -> Option<Vec<u8>> {
    if url.len() <= 5 {
        return None;
    }
    let rest = &url[5..];
    let semi = rest.iter().position(|&c| c == b';')?;
    let tail = &rest[semi + 1..];
    (tail.len() > 7).then(|| inline_part(&rest[..semi], &tail[7..], false))
}

/// antigravityDemotedSystemText.
fn demoted_text(text: Vec<u8>, demoted: bool) -> Vec<u8> {
    if !demoted || trim_space(&text).is_empty() {
        return text;
    }
    system_reminder_text(&text)
}

/// ConvertOpenAIRequestToAntigravity.
/// Also refuses (`UserTurnDrops`, f51624aa) a user turn left with nothing to send by
/// attachments Antigravity cannot receive.
fn convert(model: &str, raw: &[u8]) -> Result<Vec<u8>, Error> {
    let names = sanitized_function_name_map(raw);
    let mut drops = UserTurnDrops::default();
    let mut out = br#"{"project":"","request":{"contents":[]},"model":"gemini-2.5-pro"}"#.to_vec();
    gj::set_str(&mut out, "model", model);
    let config = gj::get(raw, "generationConfig");
    let config = if config.exists() {
        config
    } else {
        gj::get(raw, "generation_config")
    };
    if config.exists() {
        gj::set_raw(&mut out, CONFIG, &config.raw);
    }
    let effort = gj::get(raw, "reasoning_effort");
    if effort.exists() {
        let effort = go_lower(trim_space(&effort.bytes()));
        if effort == b"auto" {
            gj::set_int(&mut out, &format!("{THINKING}.thinkingBudget"), -1);
        } else if !effort.is_empty() {
            gj::set_str(&mut out, &format!("{THINKING}.thinkingLevel"), effort);
        }
    }
    normalize_thinking_config(&mut out);
    let summary = thinking::extract_summary(raw, "openai");
    out = thinking::apply_summary(out, "antigravity", summary);

    for (from, to) in [("temperature", "temperature"), ("top_p", "topP"), ("top_k", "topK")] {
        let v = gj::get(raw, from);
        if v.kind == Kind::Number {
            gj::set_f64(&mut out, &format!("{CONFIG}.{to}"), v.num);
        }
    }
    let max_tokens = gj::get(raw, "max_tokens");
    let max_completion = gj::get(raw, "max_completion_tokens");
    if max_tokens.kind == Kind::Number {
        gj::set_f64(&mut out, "request.generationConfig.maxOutputTokens", max_tokens.num);
    } else if max_completion.kind == Kind::Number {
        gj::set_f64(&mut out, "request.generationConfig.maxOutputTokens", max_completion.num);
    }
    let format = gj::get(raw, "response_format");
    if format.exists() {
        let kind = go_lower(trim_space(&format.get("type").bytes()));
        if kind == b"json_object" || kind == b"json_schema" {
            for key in [
                "responseSchema",
                "responseJsonSchema",
                "response_schema",
                "response_json_schema",
            ] {
                gj::delete(&mut out, &format!("{CONFIG}.{key}"));
            }
            gj::set_str(
                &mut out,
                "request.generationConfig.responseMimeType",
                "application/json",
            );
            let schema = format.get("json_schema.schema");
            if kind == b"json_schema" && schema.exists() {
                gj::set_raw(&mut out, "request.generationConfig.responseSchema", &schema.raw);
            }
        }
    }
    let n = gj::get(raw, "n");
    if n.kind == Kind::Number && n.int() > 1 {
        gj::set_int(&mut out, "request.generationConfig.candidateCount", n.int());
    }
    let modalities = gj::get(raw, "modalities");
    if modalities.is_array() {
        let mods: Vec<&str> = modalities
            .array()
            .iter()
            .filter_map(|m| match go_lower(&m.bytes()).as_slice() {
                b"text" => Some("TEXT"),
                b"image" => Some("IMAGE"),
                _ => None,
            })
            .collect();
        if !mods.is_empty() {
            gj::set_strs(&mut out, "request.generationConfig.responseModalities", &mods);
        }
    }
    let image_config = gj::get(raw, "image_config");
    if image_config.is_object() {
        for (from, to) in [("aspect_ratio", "aspectRatio"), ("image_size", "imageSize")] {
            let v = image_config.get(from);
            if v.kind == Kind::String {
                gj::set_str(&mut out, &format!("{CONFIG}.imageConfig.{to}"), &v.s);
            }
        }
    }

    let messages = gj::get(raw, "messages");
    if messages.is_array() {
        let (system, contents) = convert_messages(&messages.array(), &names, &mut drops)?;
        if !system.is_empty() {
            gj::set_raw(&mut out, "request.systemInstruction", content_node("user", &system));
        }
        gj::set_items(&mut out, "request.contents", &contents);
    }
    apply_tools(&mut out, raw, &names);
    apply_tool_choice(&mut out, raw, &names);
    if go_lower(model.as_bytes()).windows(6).any(|w| w == b"claude") {
        out = sanitize_claude_signatures(out);
    }
    drops.result()?;
    Ok(attach_default_safety_settings(out, "request.safetySettings"))
}

/// normalizeAntigravityOpenAIThinkingConfig: snake-case and misplaced thinking fields of a
/// passed-through generationConfig move into camelCase `thinkingConfig`.
pub(crate) fn normalize_thinking_config(out: &mut Vec<u8>) {
    let include = format!("{THINKING}.includeThoughts");
    for prefix in ["thinking_config", "thinkingConfig"] {
        for key in ["includeThoughts", "include_thoughts"] {
            let source = format!("{CONFIG}.{prefix}.{key}");
            let value = gj::get(out, &source).into_owned();
            if value.exists() {
                set_bool_if_valid(out, &include, &value);
                if !value.is_bool() {
                    gj::delete(out, &source);
                }
            }
        }
        for (key, target) in [
            ("thinkingLevel", "thinkingLevel"),
            ("thinking_level", "thinkingLevel"),
            ("thinkingBudget", "thinkingBudget"),
            ("thinking_budget", "thinkingBudget"),
        ] {
            let value = gj::get(out, &format!("{CONFIG}.{prefix}.{key}")).into_owned();
            if value.exists() {
                let path = format!("{THINKING}.{target}");
                let current = gj::get(out, &path);
                if !(current.exists() && current.raw == value.raw) {
                    gj::set_raw(out, &path, &value.raw);
                }
            }
        }
    }
    for key in ["includeThoughts", "include_thoughts"] {
        let value = gj::get(out, &format!("{CONFIG}.{key}")).into_owned();
        if value.exists() {
            set_bool_if_valid(out, &include, &value);
        }
    }
    for path in [
        "thinking_config",
        "thinkingConfig.include_thoughts",
        "thinkingConfig.thinking_level",
        "thinkingConfig.thinking_budget",
        "includeThoughts",
        "include_thoughts",
    ] {
        let path = format!("{CONFIG}.{path}");
        if gj::get(out, &path).exists() {
            gj::delete(out, &path);
        }
    }
}

/// setAntigravityOpenAIBoolResultIfValid: booleans are copied when they differ.
fn set_bool_if_valid(out: &mut Vec<u8>, path: &str, value: &Res<'_>) {
    if !value.is_bool() {
        return;
    }
    let want = value.kind == Kind::True;
    if gj::get(out, path).kind != value.kind {
        gj::set_bool(out, path, want);
    }
}

/// JSON values as bytes.
type Nodes = Vec<Vec<u8>>;

/// The system instruction parts and the contents for `messages`.
fn convert_messages(
    arr: &[Res<'_>],
    names: &HashMap<Vec<u8>, Vec<u8>>,
    drops: &mut UserTurnDrops,
) -> Result<(Nodes, Nodes), Error> {
    let mut system = vec![];
    let mut contents = vec![];
    let mut room = MAX_REPEATED_RESPONSE_BYTES;
    let mut in_conversation = false;
    for (i, m) in arr.iter().enumerate() {
        let role = m.get("role").bytes().into_owned();
        let content = m.get("content");
        let system_like = role == b"system" || role == b"developer";
        if system_like && arr.len() > 1 && !in_conversation {
            if content.kind == Kind::String {
                system.push(text_part(&content.s));
            } else if content.is_object() && content.get("type").bytes().as_ref() == b"text" {
                system.push(text_part(&content.get("text").bytes()));
            } else if content.is_array() {
                for item in content.array() {
                    system.push(text_part(&item.get("text").bytes()));
                }
            }
        } else if role == b"user" || system_like {
            in_conversation = true;
            let parts = user_parts(&content, system_like, drops);
            // Whitespace-only text is forwarded but never keeps an emptied turn alive.
            drops.end_turn(parts.iter().filter(|p| gemini_part_is_sendable(p)).count());
            if !parts.is_empty() {
                contents.push(content_node("user", &parts));
            }
        } else if role == b"assistant" {
            in_conversation = true;
            assistant(arr, i, m, &content, names, &mut contents, &mut room)?;
        }
    }
    Ok((system, contents))
}

fn user_parts(content: &Res<'_>, demoted: bool, drops: &mut UserTurnDrops) -> Vec<Vec<u8>> {
    let mut parts = vec![];
    if content.kind == Kind::String {
        parts.push(text_part(&demoted_text(content.s.to_vec(), demoted)));
    } else if content.is_object() && content.get("type").bytes().as_ref() == b"text" {
        parts.push(text_part(&demoted_text(
            content.get("text").bytes().into_owned(),
            demoted,
        )));
    } else if content.is_array() {
        for item in content.array() {
            match item.get("type").bytes().as_ref() {
                b"text" => {
                    let text = item.get("text").bytes().into_owned();
                    if !text.is_empty() {
                        parts.push(text_part(&demoted_text(text, demoted)));
                    }
                }
                // Only a base64 data URL can be inlined; a remote URL has no equivalent.
                kind @ (b"image_url" | b"video_url") => {
                    let field = if kind == b"image_url" {
                        "image_url.url"
                    } else {
                        "video_url.url"
                    };
                    match normalize_openai_file_data(b"", b"", &item.get(field).bytes()) {
                        Some((mime, data)) => parts.push(inline_part(&mime, &data, false)),
                        None => drops.drop_part(&String::from_utf8_lossy(kind)),
                    }
                }
                b"file" => {
                    let filename = item.get("file.filename").bytes();
                    let data = item.get("file.file_data").bytes();
                    match normalize_openai_file_data(&filename, b"", &data) {
                        Some((mime, data)) => parts.push(inline_part(&mime, &data, false)),
                        None => drops.drop_part("file"),
                    }
                }
                b"input_audio" => {
                    let data = item.get("input_audio.data").bytes();
                    if data.is_empty() {
                        drops.drop_part("input_audio");
                    } else {
                        let mime = audio_mime(&item.get("input_audio.format").bytes());
                        parts.push(inline_part(&mime, &data, true));
                    }
                }
                _ => {}
            }
        }
    }
    parts
}

fn assistant(
    arr: &[Res<'_>],
    i: usize,
    m: &Res<'_>,
    content: &Res<'_>,
    names: &HashMap<Vec<u8>, Vec<u8>>,
    contents: &mut Vec<Vec<u8>>,
    room: &mut usize,
) -> Result<(), Error> {
    let mut parts = vec![];
    let reasoning = m.get("reasoning_content");
    if reasoning.kind == Kind::String && !reasoning.s.is_empty() {
        let mut part = text_part(&reasoning.s);
        gj::set_bool(&mut part, "thought", true);
        parts.push(part);
    }
    if content.kind == Kind::String && !content.s.is_empty() {
        parts.push(text_part(&content.s));
    } else if content.is_array() {
        for item in content.array() {
            match item.get("type").bytes().as_ref() {
                b"text" => {
                    let text = item.get("text").bytes();
                    if !text.is_empty() {
                        parts.push(text_part(&text));
                    }
                }
                b"image_url" => parts.extend(data_url_part(&item.get("image_url.url").bytes())),
                _ => {}
            }
        }
    }
    let calls = m.get("tool_calls");
    if !calls.is_array() {
        if !parts.is_empty() {
            contents.push(content_node("model", &parts));
        }
        return Ok(());
    }
    let called = call_parts(&calls, names, &mut parts);
    if !parts.is_empty() {
        contents.push(content_node("model", &parts));
    }
    let response_parts = response_parts(&arr[i + 1..], &called, room)?;
    if !response_parts.is_empty() {
        contents.push(content_node("user", &response_parts));
    }
    Ok(())
}

/// A call sent upstream: its client ID, function ID and function name.
type Called = (Vec<u8>, Vec<u8>, Vec<u8>);

/// Adds the `functionCall` parts of `tool_calls`; a repeated ID takes the first free
/// `_<n>` suffix.
fn call_parts(calls: &Res<'_>, names: &HashMap<Vec<u8>, Vec<u8>>, parts: &mut Vec<Vec<u8>>) -> Vec<Called> {
    let mut called = vec![];
    let mut used: HashSet<Vec<u8>> = HashSet::new();
    // Per base ID, the next suffix to try: every lower one is taken.
    let mut suffixes: HashMap<Vec<u8>, usize> = HashMap::new();
    for call in calls.array() {
        if call.get("type").bytes().as_ref() != b"function" {
            continue;
        }
        let raw_id = call.get("id").bytes().into_owned();
        let base = sanitize_claude_tool_id(&raw_id);
        let mut id = base.clone();
        while !used.insert(id.clone()) {
            let suffix = suffixes.entry(base.clone()).or_insert(1);
            id = [&base[..], format!("_{suffix}").as_bytes()].concat();
            *suffix += 1;
        }
        let name = map_sanitized_function_name(names, &call.get("function.name").bytes());
        if name.is_empty() {
            continue;
        }
        let args = call.get("function.arguments").bytes();
        let mut part = br#"{"functionCall":{"id":"","name":""}}"#.to_vec();
        gj::set_str(&mut part, "functionCall.id", &id);
        gj::set_str(&mut part, "functionCall.name", &name);
        if gj::valid(&args) {
            gj::set_raw(&mut part, "functionCall.args", &args);
        } else {
            // sjson stores a []byte value as a JSON string.
            gj::set_str(&mut part, "functionCall.args.params", &args);
        }
        gj::set_str(&mut part, "thoughtSignature", SKIP_SIGNATURE);
        parts.push(part);
        called.push((raw_id, id, name));
    }
    called
}

/// One response part per call, from the tool messages before the next assistant turn. Copies
/// for calls that repeat an ID take their bytes from `room`.
fn response_parts(rest: &[Res<'_>], called: &[Called], room: &mut usize) -> Result<Nodes, Error> {
    let mut responses: HashMap<Vec<u8>, Vec<u8>> = HashMap::new();
    for next in rest {
        let role = next.get("role").bytes();
        if role.as_ref() == b"assistant" {
            break;
        }
        if role.as_ref() == b"tool" {
            let id = next.get("tool_call_id").bytes().into_owned();
            if !id.is_empty() {
                responses.insert(id, next.get("content").bytes().into_owned());
            }
        }
    }
    let mut answered = HashSet::new();
    let mut response_parts = vec![];
    for (raw_id, id, name) in called {
        let mut part = br#"{"functionResponse":{"id":"","name":""}}"#.to_vec();
        gj::set_str(&mut part, "functionResponse.id", id);
        gj::set_str(&mut part, "functionResponse.name", name);
        let response = responses.get(raw_id).filter(|r| !r.is_empty());
        let result = response.map_or(&b"{}"[..], Vec::as_slice);
        gj::set_str(&mut part, "functionResponse.response.result", result);
        if response.is_some() && !answered.insert(raw_id) {
            *room = room
                .checked_sub(part.len())
                .ok_or_else(|| Error("repeated tool call ids copy too many tool response bytes".into()))?;
        }
        response_parts.push(part);
    }
    Ok(response_parts)
}

/// Function declarations (renamed, deduplicated, without `strict`) and passed-through
/// Google Search, code execution and URL context tools.
fn apply_tools(out: &mut Vec<u8>, raw: &[u8], names: &HashMap<Vec<u8>, Vec<u8>>) {
    let tools = gj::get(raw, "tools");
    let list = tools.array();
    if !tools.is_array() || list.is_empty() {
        return;
    }
    let mut declarations = vec![];
    let (mut search, mut code, mut url) = (vec![], vec![], vec![]);
    for t in &list {
        if t.get("type").bytes().as_ref() == b"function" {
            let f = t.get("function");
            if f.is_object() {
                let Some(mut decl) = function_declaration(&f) else {
                    continue;
                };
                let name = f.get("name");
                let original = name.bytes();
                let mapped = map_sanitized_function_name(names, &original);
                if name.kind != Kind::String || mapped != *original {
                    gj::set_str(&mut decl, "name", &mapped);
                }
                if gj::get(&decl, "strict").exists() {
                    gj::delete(&mut decl, "strict");
                }
                declarations.push(decl);
            }
        }
        for (key, wrapper, nodes) in [
            ("google_search", "googleSearch", &mut search),
            ("code_execution", "codeExecution", &mut code),
            ("url_context", "urlContext", &mut url),
        ] {
            let v = t.get(key);
            if v.exists() {
                let mut node = b"{}".to_vec();
                gj::set_raw(&mut node, wrapper, &v.raw);
                nodes.push(node);
            }
        }
    }
    let deduplicated = deduplicate_declarations(&gj::join(&declarations));
    let has_function = deduplicated.len() > 2;
    if has_function || !search.is_empty() || !code.is_empty() || !url.is_empty() {
        let mut items = vec![];
        if has_function {
            let mut node = br#"{"functionDeclarations":[]}"#.to_vec();
            gj::set_raw(&mut node, "functionDeclarations", &deduplicated);
            items.push(node);
        }
        items.extend(search);
        items.extend(code);
        items.extend(url);
        gj::set_raw(out, "request.tools", gj::join(&items));
    }
}

/// util.DeduplicateFunctionDeclarations: the first declaration of each non-empty name.
pub(crate) fn deduplicate_declarations(raw: &[u8]) -> Vec<u8> {
    let parsed = gj::parse(raw);
    if !parsed.is_array() {
        return raw.to_vec();
    }
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    let kept: Vec<Vec<u8>> = parsed
        .array()
        .iter()
        .filter(|d| {
            let name = d.get("name").bytes().into_owned();
            name.is_empty() || seen.insert(name)
        })
        .map(|d| d.raw.to_vec())
        .collect();
    gj::join(&kept)
}

/// applyOpenAIToolChoiceToAntigravity.
fn apply_tool_choice(out: &mut Vec<u8>, raw: &[u8], names: &HashMap<Vec<u8>, Vec<u8>>) {
    let choice = gj::get(raw, "tool_choice");
    if !choice.exists() {
        return;
    }
    let mut allowed: Vec<u8> = vec![];
    let mode = if choice.kind == Kind::String {
        match go_lower(trim_space(&choice.bytes())).as_slice() {
            b"none" => "NONE",
            b"auto" => "AUTO",
            b"required" | b"any" => "ANY",
            _ => "",
        }
    } else if choice.is_object() {
        match go_lower(trim_space(&choice.get("type").bytes())).as_slice() {
            b"none" => "NONE",
            b"function" => {
                allowed = choice.get("function.name").bytes().into_owned();
                "ANY"
            }
            _ => "",
        }
    } else {
        ""
    };
    if mode.is_empty() {
        return;
    }
    gj::set_str(out, "request.toolConfig.functionCallingConfig.mode", mode);
    if mode == "NONE" {
        gj::delete(out, "request.tools");
    }
    if !trim_space(&allowed).is_empty() {
        let mapped = map_sanitized_function_name(names, &allowed);
        gj::set_strs(
            out,
            "request.toolConfig.functionCallingConfig.allowedFunctionNames",
            &[mapped],
        );
    }
}

#[cfg(test)]
mod tests;
