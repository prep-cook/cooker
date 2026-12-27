//! OpenAI Responses client, Gemini Interactions upstream: the request
//! (internal/translator/openai/interactions/responses/interactions_openai_responses_request.go)
//! and the Responses items both directions of the pair build. The response side lives in
//! [`crate::xlate::responses_interactions_response`].

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use crate::json::{self as gj, Kind, Res};

use crate::xlate::claude_responses::qualify_namespace_name;
use crate::xlate::common::{UserTurnDrops, go_lower, normalize_openai_file_data, trim_space};
use crate::xlate::gemini_interactions::first_existing;
use crate::xlate::openai_interactions::{
    antigravity_name_to_client, antigravity_name_to_upstream, first_nonblank, is_antigravity, json_string_value,
    text_step,
};
use crate::xlate::responses_interactions_response as response;
use crate::xlate::responses_tools::{self as tools, Identity};
use crate::xlate::{Registered, apply_patch};

mod devin;
#[cfg(test)]
pub(crate) use devin::{obfuscate_exec_command_description, obfuscate_write_stdin_description};
mod request;
use devin::is_devin;
pub(crate) use devin::{is_devin_automation_update, sanitize_devin_description};
use request::call_id;
pub(crate) use request::responses_to_interactions;

/// OpenAI Responses client, Interactions upstream.
pub static RESPONSES_TO_INTERACTIONS: Registered = registered!(
    OpenAIResponse -> Interactions,
    request: |ctx, body| responses_to_interactions(ctx.model, body, ctx.stream),
    non_stream: response::interactions_to_responses_non_stream,
    go_stream: response::interactions_to_responses_stream,
    token_count: None,
);

fn string(res: &Res<'_>) -> Vec<u8> {
    res.bytes().into_owned()
}

/// requestModel: the requested model unless blank, else the body's.
fn request_model(model: &str, root: &Res<'_>) -> Vec<u8> {
    if trim_space(model.as_bytes()).is_empty() {
        string(&root.get("model"))
    } else {
        model.as_bytes().to_vec()
    }
}

/// Reasoning summary parts for the given texts.
pub(crate) fn summary_parts(texts: &[Vec<u8>]) -> Vec<Vec<u8>> {
    texts
        .iter()
        .map(|text| {
            let mut part = br#"{"type":"summary_text","text":""}"#.to_vec();
            gj::set_str(&mut part, "text", text);
            part
        })
        .collect()
}

/// interactionsContentTexts.
pub(crate) fn content_texts(content: &Res<'_>) -> Vec<Vec<u8>> {
    if content.kind == Kind::String {
        return vec![string(content)];
    }
    let mut texts = vec![];
    if content.is_array() {
        content.each(|_, part| {
            let text = first_nonblank(&[&part.get("text").bytes(), &part.get("content.text").bytes()]);
            if !text.is_empty() {
                texts.push(text);
            }
            true
        });
    }
    texts
}

/// interactionsMediaDataURL (Responses package).
fn media_data_url(part: &Res<'_>) -> Vec<u8> {
    let url = first_nonblank(&[
        &part.get("image_url").bytes(),
        &part.get("file_data").bytes(),
        &part.get("url").bytes(),
    ]);
    if !url.is_empty() {
        return url;
    }
    let data = string(&part.get("data"));
    if data.is_empty() {
        return vec![];
    }
    let mut mime = string(&part.get("mime_type"));
    if mime.is_empty() {
        mime = b"application/octet-stream".to_vec();
    }
    [&b"data:"[..], &mime, b";base64,", &data].concat()
}

/// interactionsContentPartToResponses.
pub(crate) fn content_part_to_responses(part: &Res<'_>, role: &str) -> Option<Vec<u8>> {
    let mut kind = string(&part.get("type"));
    if kind.is_empty() && part.get("text").exists() {
        kind = b"text".to_vec();
    }
    let assistant = role == "assistant";
    let mut out;
    match kind.as_slice() {
        b"text" => {
            out = br#"{"type":"","text":""}"#.to_vec();
            gj::set_str(&mut out, "type", if assistant { "output_text" } else { "input_text" });
            gj::set_str(&mut out, "text", part.get("text").bytes());
        }
        b"image" => {
            out = br#"{"type":""}"#.to_vec();
            gj::set_str(&mut out, "type", if assistant { "output_image" } else { "input_image" });
            let url = media_data_url(part);
            if !url.is_empty() {
                gj::set_str(&mut out, "image_url", &url);
            }
        }
        b"audio" => {
            out = br#"{"type":"output_text","text":""}"#.to_vec();
            let mime = string(&part.get("mime_type"));
            let format = if mime.is_empty() {
                b"unknown".to_vec()
            } else {
                match mime.iter().position(|&c| c == b'/') {
                    Some(slash) if slash + 1 < mime.len() => mime[slash + 1..].to_vec(),
                    _ => mime,
                }
            };
            let text = [&b"Audio content: inline data (Format: "[..], &format, b")"].concat();
            gj::set_str(&mut out, "text", &text);
        }
        b"video" | b"document" => {
            out = br#"{"type":""}"#.to_vec();
            gj::set_str(&mut out, "type", if assistant { "output_file" } else { "input_file" });
            let url = media_data_url(part);
            if !url.is_empty() {
                gj::set_str(&mut out, "file_data", &url);
            }
            let filename = string(&part.get("filename"));
            if !filename.is_empty() {
                gj::set_str(&mut out, "filename", &filename);
            }
        }
        _ => return None,
    }
    Some(out)
}

/// interactionsFunctionCallToResponsesWithIdentity.
pub(crate) fn function_call_item(
    item: &Res<'_>,
    antigravity: bool,
    identities: &HashMap<Vec<u8>, Identity>,
) -> Vec<u8> {
    let raw_name = string(&item.get("name"));
    let mut name = if antigravity {
        antigravity_name_to_client(&raw_name)
    } else {
        raw_name.clone()
    };
    let mut namespace = vec![];
    let mut custom = false;
    if let Some(identity) = identities.get(&raw_name).or_else(|| identities.get(&name)) {
        name = identity.name.clone();
        namespace = identity.namespace.clone();
        custom = identity.custom;
    }
    let id = call_id(item);
    let arguments = json_string_value(&item.get("arguments"), b"{}");
    let mut out = if custom {
        br#"{"type":"custom_tool_call","call_id":"","name":"","input":""}"#.to_vec()
    } else {
        br#"{"type":"function_call","call_id":"","name":"","arguments":"{}"}"#.to_vec()
    };
    if !id.is_empty() {
        gj::set_str(&mut out, "call_id", &id);
    }
    if !namespace.is_empty() {
        gj::set_str(&mut out, "namespace", &namespace);
    }
    gj::set_str(&mut out, "name", &name);
    if custom {
        gj::set_str(&mut out, "input", tools::unwrap_custom_tool_input(&arguments));
    } else {
        gj::set_str_no_html(&mut out, "arguments", &arguments);
    }
    out
}

/// interactionsToolIdentityMap: the client identity of every winning Responses tool, keyed
/// by the name sent upstream (the Antigravity-renamed name when `antigravity`).
pub(crate) fn tool_identity_map(raw: &[u8], antigravity: bool) -> HashMap<Vec<u8>, Identity> {
    let mut root = gj::parse(raw);
    let request = root.get("request");
    if request.exists() {
        root = request;
    }
    let descriptors = tools::descriptors(&root);
    tools::winners(&descriptors)
        .iter()
        .map(|(name, &order)| {
            let d = &descriptors[order];
            let key = if antigravity {
                antigravity_name_to_upstream(name)
            } else {
                name.clone()
            };
            let identity = Identity {
                name: d.local_name.clone(),
                namespace: d.namespace.clone(),
                custom: d.custom,
                apply_patch: apply_patch::is_custom_tool(&d.tool),
                tool_search: false,
            };
            (key, identity)
        })
        .collect()
}
