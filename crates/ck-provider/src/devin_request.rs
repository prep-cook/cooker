//! Devin request parsing (devin_executor.go `parseInteractionsPayload` and helpers):
//! the Interactions payload (or an untranslated OpenAI `messages` body) becomes the
//! system prompt, history prompts, tools and generation settings that
//! [`crate::devin_wire::build_chat_request`] encodes.
//!
//! Signatures, reasoning and images the translator dropped are recovered from the
//! client's original request (`supplementSignaturesFromOriginal`,
//! `supplementImagesFromOriginal`).

use crate::gostr::trim_space;
use crate::json::{self as gj, Kind, Res};
use crate::signature::{Provider, detect_provider};
use ck_config::gostr::GoStr;

use crate::devin_wire::{
    DEFAULT_MAX_TOKENS, Image, Prompt, Tool, ToolCall, contains, is_codex_app_automation_update,
    sanitize_tool_description,
};

mod content;
use content::*;
mod supplement;
pub(crate) use supplement::parse_signature;
use supplement::*;

/// `devinEmptyToolResultPlaceholder`.
const EMPTY_TOOL_RESULT: &[u8] = b"{}";

/// What `parseInteractionsPayload` returns.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Parsed {
    pub system: Vec<u8>,
    pub prompts: Vec<Prompt>,
    pub tools: Vec<Tool>,
    pub temperature: Option<f64>,
    pub max_tokens: i64,
    pub session_id: Vec<u8>,
    pub cascade_id: Vec<u8>,
    pub thinking_level: String,
    pub budget: i64,
}

fn lower(b: &[u8]) -> String {
    String::from_utf8_lossy(trim_space(b)).go_lower()
}

fn s(r: &Res<'_>) -> Vec<u8> {
    r.bytes().into_owned()
}

/// `firstNonEmpty`: the first value that is not blank, untrimmed.
fn first_non_empty(values: &[Vec<u8>]) -> Vec<u8> {
    values
        .iter()
        .find(|v| !trim_space(v).is_empty())
        .cloned()
        .unwrap_or_default()
}

fn message_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// `parseInteractionsPayload`. Refuses a request whose tool images would repeat past a limit.
pub(crate) fn parse_interactions(payload: &[u8], original: &[u8]) -> Result<Parsed, crate::xlate::Error> {
    let root = gj::parse(payload);
    let orig = gj::parse(original);
    let mut p = Parsed {
        system: trim_space(&root.get("system_instruction").bytes()).to_vec(),
        ..Parsed::default()
    };
    if p.system.is_empty() {
        p.system = trim_space(&root.get("systemInstruction").bytes()).to_vec();
    }
    let mut gen_cfg = root.get("generation_config");
    if !gen_cfg.exists() {
        gen_cfg = root.get("generationConfig");
    }
    if gen_cfg.exists() {
        let t = gen_cfg.get("temperature");
        if t.exists() {
            p.temperature = Some(t.float());
        }
        p.max_tokens = gen_cfg.get("max_output_tokens").int();
        p.thinking_level = gen_cfg.get("thinking_level").str().into_owned();
        p.budget = gen_cfg.get("thinking_config.thinking_budget").int();
    }
    if p.temperature.is_none() {
        if orig.get("temperature").exists() {
            p.temperature = Some(orig.get("temperature").float());
        } else if root.get("temperature").exists() {
            p.temperature = Some(root.get("temperature").float());
        }
    }
    if p.max_tokens <= 0 {
        p.max_tokens = DEFAULT_MAX_TOKENS;
    }
    let session = |r: &Res<'_>| {
        first_non_empty(&[
            s(&r.get("session_id")),
            s(&r.get("sessionId")),
            s(&r.get("conversation_id")),
            s(&r.get("previous_interaction_id")),
        ])
    };
    p.session_id = trim_space(&session(&root)).to_vec();
    if p.session_id.is_empty() && !original.is_empty() {
        p.session_id = trim_space(&session(&orig)).to_vec();
    }
    p.cascade_id.clone_from(&p.session_id);

    let mut pending: Vec<Vec<u8>> = Vec::new();
    let input = root.get("input");
    if input.is_array() {
        for step in input.array() {
            match lower(&step.get("type").bytes()).as_str() {
                "user_input" => {
                    let (content, images, dropped_part) = step_content(&step);
                    p.prompts.push(Prompt {
                        message_id: message_id(),
                        source: 1,
                        content,
                        images,
                        dropped_part,
                        ..Prompt::default()
                    });
                }
                "model_output" => {
                    let text = step_text(&step);
                    let (signature, signature_type) = step_signature(&step);
                    match p.prompts.last_mut().filter(|last| last.source == 2) {
                        Some(last) => {
                            join_into(&mut last.content, b"\n", &text);
                            if !signature.is_empty() && last.signature.is_empty() {
                                last.signature = signature;
                                last.signature_type = signature_type;
                            }
                        }
                        None => p.prompts.push(Prompt {
                            message_id: message_id(),
                            source: 2,
                            content: text,
                            signature,
                            signature_type,
                            ..Prompt::default()
                        }),
                    }
                }
                "thought" => {
                    let text = step_text(&step);
                    let (signature, signature_type) = step_signature(&step);
                    match p.prompts.last_mut().filter(|last| last.source == 2) {
                        Some(last) => {
                            join_into(&mut last.thinking, b"\n\n", &text);
                            if !signature.is_empty() && last.signature.is_empty() {
                                last.signature = signature;
                                last.signature_type = signature_type;
                            }
                        }
                        None => p.prompts.push(Prompt {
                            message_id: message_id(),
                            source: 2,
                            thinking: text,
                            signature,
                            signature_type,
                            ..Prompt::default()
                        }),
                    }
                }
                "function_call" => {
                    let id = first_non_empty(&[s(&step.get("id")), s(&step.get("call_id"))]);
                    let call = ToolCall {
                        id: id.clone(),
                        name: s(&step.get("name")),
                        arguments: arguments(&step.get("arguments")),
                    };
                    match p.prompts.last_mut().filter(|last| last.source == 2) {
                        Some(last) => last.tool_calls.push(call),
                        None => p.prompts.push(Prompt {
                            message_id: message_id(),
                            source: 2,
                            tool_calls: vec![call],
                            ..Prompt::default()
                        }),
                    }
                    pending.push(id);
                }
                "function_result" => {
                    let id = first_non_empty(&[s(&step.get("call_id")), s(&step.get("id"))]);
                    let (content, images) = function_result_content(&step);
                    p.prompts.push(tool_result(&mut pending, id, content, images));
                }
                _ => {}
            }
        }
    } else if root.get("messages").is_array() {
        // An untranslated OpenAI body.
        for m in root.get("messages").array() {
            match lower(&m.get("role").bytes()).as_str() {
                "system" | "developer" => {
                    if p.system.is_empty() {
                        p.system = s(&m.get("content"));
                    }
                }
                "user" => {
                    let (content, images, dropped_part) = step_content(&m);
                    p.prompts.push(Prompt {
                        message_id: message_id(),
                        source: 1,
                        content,
                        images,
                        dropped_part,
                        ..Prompt::default()
                    });
                }
                "assistant" => {
                    let content = step_text(&m);
                    let mut tool_calls = Vec::new();
                    let calls = m.get("tool_calls");
                    if calls.is_array() {
                        for tc in calls.array() {
                            let id = first_non_empty(&[s(&tc.get("id")), s(&tc.get("call_id"))]);
                            let mut name = s(&tc.get("function.name"));
                            if name.is_empty() {
                                name = s(&tc.get("name"));
                            }
                            let mut args = tc.get("function.arguments");
                            if !args.exists() {
                                args = tc.get("arguments");
                            }
                            tool_calls.push(ToolCall {
                                id: id.clone(),
                                name,
                                arguments: arguments(&args),
                            });
                            pending.push(id);
                        }
                    }
                    p.prompts.push(Prompt {
                        message_id: message_id(),
                        source: 2,
                        content,
                        tool_calls,
                        ..Prompt::default()
                    });
                }
                "tool" => {
                    let id = first_non_empty(&[s(&m.get("tool_call_id")), s(&m.get("id")), s(&m.get("call_id"))]);
                    let (content, images) = function_result_content(&m);
                    p.prompts.push(tool_result(&mut pending, id, content, images));
                }
                _ => {}
            }
        }
    }
    if !original.is_empty() {
        supplement_signatures(original, &mut p.prompts);
        supplement_images(original, &mut p.prompts)?;
    }
    p.tools = tools(&root.get("tools"));
    Ok(p)
}

/// `content += sep + text` when content is non-empty, else `content = text`.
fn join_into(target: &mut Vec<u8>, sep: &[u8], text: &[u8]) {
    if target.is_empty() {
        *target = text.to_vec();
    } else {
        target.extend_from_slice(sep);
        target.extend_from_slice(text);
    }
}

/// A function call's arguments: a string's value, else the raw JSON.
fn arguments(r: &Res<'_>) -> Vec<u8> {
    if r.kind == Kind::String {
        s(r)
    } else if r.exists() {
        r.raw().to_vec()
    } else {
        Vec::new()
    }
}

fn step_signature(step: &Res<'_>) -> (Vec<u8>, Vec<u8>) {
    let raw = first_non_empty(&[s(&step.get("signature")), s(&step.get("thought_signature"))]);
    let (bytes, kind) = parse_signature(&raw);
    (bytes, kind.as_bytes().to_vec())
}

/// Every key of `obj`, in document order (duplicates included).
fn keys(obj: &Res<'_>) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    obj.each(|k, _| {
        out.push(k.bytes().into_owned());
        true
    });
    out
}

/// `isProtocolWrapperObject`.
fn is_wrapper(obj: &Res<'_>, key: &str) -> bool {
    if !obj.is_object() || !obj.get(key).exists() {
        return false;
    }
    let names = keys(obj);
    if lower(&obj.get("type").bytes()) == "tool_result" {
        return names.iter().all(|k| {
            k.as_slice() == key.as_bytes()
                || matches!(
                    k.as_slice(),
                    b"type" | b"tool_use_id" | b"id" | b"is_error" | b"cache_control"
                )
        });
    }
    let mut has = false;
    for k in &names {
        if k.as_slice() == key.as_bytes() {
            has = true;
        } else if k.as_slice() != b"cache_control" {
            return false;
        }
    }
    has
}

/// A `{"type":"text","text":...}` part with nothing else but `cache_control`.
fn is_pure_text(item: &Res<'_>) -> bool {
    keys(item)
        .iter()
        .all(|k| matches!(k.as_slice(), b"type" | b"text" | b"cache_control"))
}

/// `extractFunctionResultTarget`.
fn result_target(target: &Res<'_>) -> (Vec<u8>, Vec<Image>) {
    if !target.exists() {
        return Default::default();
    }
    if target.kind == Kind::String {
        return (s(target), Vec::new());
    }
    if let Some(img) = image(target) {
        return (Vec::new(), vec![img]);
    }
    if target.is_object() {
        for key in ["content", "output", "result"] {
            if is_wrapper(target, key) {
                return result_target(&target.get(key));
            }
        }
        if lower(&target.get("type").bytes()) == "text" && is_pure_text(target) {
            return (s(&target.get("text")), Vec::new());
        }
        return (target.raw().to_vec(), Vec::new());
    }
    if target.is_array() {
        let mut texts: Vec<Vec<u8>> = Vec::new();
        let mut images = Vec::new();
        let mut structured = false;
        for item in target.array() {
            if let Some(img) = image(&item) {
                images.push(img);
                structured = true;
                continue;
            }
            if item.is_object() {
                if let Some(key) = ["content", "output", "result"]
                    .into_iter()
                    .find(|k| is_wrapper(&item, k))
                {
                    structured = true;
                    let (text, imgs) = result_target(&item.get(key));
                    if !text.is_empty() {
                        texts.push(text);
                    }
                    images.extend(imgs);
                    continue;
                }
                if lower(&item.get("type").bytes()) == "text" {
                    if is_pure_text(&item) {
                        structured = true;
                        let text = s(&item.get("text"));
                        if !text.is_empty() {
                            texts.push(text);
                        }
                    } else {
                        let raw = trim_space(item.raw());
                        if !raw.is_empty() {
                            texts.push(raw.to_vec());
                        }
                    }
                    continue;
                }
            }
            let raw = trim_space(item.raw());
            if !raw.is_empty() {
                texts.push(raw.to_vec());
            }
        }
        if structured || !images.is_empty() {
            return (texts.join(&b'\n'), images);
        }
        return (target.raw().to_vec(), Vec::new());
    }
    (target.raw().to_vec(), Vec::new())
}

/// `extractFunctionResultContent`.
fn function_result_content(step: &Res<'_>) -> (Vec<u8>, Vec<Image>) {
    let mut target = step.get("result");
    if !target.exists() {
        target = step.get("output");
    }
    if !target.exists() {
        target = step.get("content");
    }
    if !target.exists() {
        return (EMPTY_TOOL_RESULT.to_vec(), Vec::new());
    }
    let (text, images) = result_target(&target);
    let mut text = with_image_headers(text, &images);
    if trim_space(&text).is_empty() && images.is_empty() {
        text = EMPTY_TOOL_RESULT.to_vec();
    }
    (text, images)
}

/// `extractInteractionsStepContent`: a user step's text and inline images, and the type
/// of the first media part Devin cannot send (or "").
fn step_content(step: &Res<'_>) -> (Vec<u8>, Vec<Image>, String) {
    let content = step.get("content");
    let mut texts: Vec<Vec<u8>> = Vec::new();
    let mut images = Vec::new();
    let mut dropped = String::new();
    if content.kind == Kind::String {
        texts.push(s(&content));
    } else if content.is_array() {
        for part in content.array() {
            if let Some(img) = image(&part) {
                images.push(img);
            } else {
                let text = s(&part.get("text"));
                if !text.is_empty() {
                    texts.push(text);
                }
                if dropped.is_empty() {
                    dropped = unsendable_media_type(&part);
                }
            }
        }
    } else if step.get("text").exists() {
        texts.push(s(&step.get("text")));
    }
    let text = texts.join(&b'\n');
    (with_image_headers(text, &images), images, dropped)
}

/// `devinUnsendableMediaType`: Devin takes only inline images, so a remote uri or any
/// audio, video or document part names its type; text and other parts give "".
fn unsendable_media_type(part: &Res<'_>) -> String {
    if !part.get("text").bytes().is_empty() {
        return String::new();
    }
    let kind = lower(trim_space(&part.get("type").bytes()));
    match kind.as_str() {
        "image" | "input_image" | "image_url" | "audio" | "input_audio" | "video" | "document" | "file"
        | "input_file" => kind,
        _ => String::new(),
    }
}

/// `CheckDevinUserTurns` (f51624aa): a user turn whose prompts dropped media and carry
/// nothing else to send is refused; otherwise the emptied prompts are removed so no
/// empty user prompt reaches upstream. A tool result keeps the surrounding turn alive.
pub(crate) fn check_user_turns(prompts: Vec<Prompt>) -> Result<Vec<Prompt>, crate::xlate::Error> {
    let has_content = |p: &Prompt| !trim_space(&p.content).is_empty() || !p.images.is_empty();
    let user = |p: &Prompt| p.source == 1 && !p.is_orphaned_tool;
    let mut run = crate::xlate::UserRun::default();
    for prompt in &prompts {
        if prompt.source == 2 {
            run.end();
        } else if user(prompt) {
            if !prompt.dropped_part.is_empty() {
                run.drop_part(&prompt.dropped_part);
            }
            if has_content(prompt) {
                run.add();
            }
        } else {
            run.add();
        }
    }
    run.end();
    run.result()?;
    Ok(prompts
        .into_iter()
        .filter(|p| !(user(p) && !p.dropped_part.is_empty() && !has_content(p)))
        .collect())
}

/// `extractInteractionsStepText`.
fn step_text(step: &Res<'_>) -> Vec<u8> {
    let content = step.get("content");
    if content.kind == Kind::String {
        return s(&content);
    }
    if content.is_array() {
        return content
            .array()
            .iter()
            .map(|p| s(&p.get("text")))
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join(&b'\n');
    }
    s(&step.get("text"))
}

/// Go `base64.StdEncoding.DecodeString`: padding required, CR and LF ignored, non-zero
/// trailing bits accepted.
fn std_base64(s: &[u8]) -> Option<Vec<u8>> {
    use base64::Engine;
    use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
    const GO_STD: GeneralPurpose = GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        GeneralPurposeConfig::new()
            .with_decode_allow_trailing_bits(true)
            .with_decode_padding_mode(DecodePaddingMode::RequireCanonical),
    );
    let cleaned: Vec<u8> = s.iter().copied().filter(|b| *b != b'\r' && *b != b'\n').collect();
    GO_STD.decode(cleaned).ok()
}
