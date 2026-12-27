//! OpenAI Chat Completions client, Gemini Interactions upstream: the request
//! (internal/translator/openai/interactions/chat-completions:
//! openai_interactions_request.go). The response side lives in
//! [`crate::xlate::openai_interactions_response`].

use crate::json::{self as gj, Kind, Res};

use crate::xlate::common::{UserTurnDrops, go_lower, normalize_openai_file_data, trim_space};
use crate::xlate::openai_interactions_response as response;
use crate::xlate::{Registered, gemini_interactions::first_existing};

mod to_interactions;
#[cfg(test)]
use to_interactions::parse_data_url;
pub(crate) use to_interactions::{openai_to_interactions, text_step};

/// OpenAI client, Interactions upstream.
pub static OPENAI_TO_INTERACTIONS: Registered = registered!(
    OpenAI -> Interactions,
    request: |ctx, body| openai_to_interactions(ctx.model, body, ctx.stream),
    non_stream: response::interactions_to_openai_non_stream,
    go_stream: response::interactions_to_openai_stream,
    token_count: None,
);

/// firstNonEmpty: the first value that is not blank, as is.
pub(crate) fn first_nonblank(values: &[&[u8]]) -> Vec<u8> {
    values
        .iter()
        .find(|v| !trim_space(v).is_empty())
        .map(|v| v.to_vec())
        .unwrap_or_default()
}

fn string(res: &Res<'_>) -> Vec<u8> {
    res.bytes().into_owned()
}

/// isAntigravityModel.
pub(crate) fn is_antigravity(model: &[u8]) -> bool {
    go_lower(model).windows(11).any(|w| w == b"antigravity")
}

const EXTERNAL_TOOL_PREFIX: &[u8] = b"external_";

/// antigravityIntrinsicBase: the name, with every leading `external_` removed, is one
/// of the agent's sandbox tools.
fn antigravity_collides(mut name: &[u8]) -> bool {
    while let Some(base) = name.strip_prefix(EXTERNAL_TOOL_PREFIX) {
        name = base;
    }
    matches!(name, b"read_file" | b"write_file" | b"execute_code")
}

/// common.AntigravityToolNameToUpstream: a client tool whose prefix chain ends in a
/// sandbox tool name gets one more `external_`, so the mapping stays injective and real
/// `external_` names remain distinguishable.
pub(crate) fn antigravity_name_to_upstream(name: &[u8]) -> Vec<u8> {
    if antigravity_collides(name) {
        [EXTERNAL_TOOL_PREFIX, name].concat()
    } else {
        name.to_vec()
    }
}

/// common.AntigravityUpstreamToolNameToClient: strips the one `external_` the upstream
/// mapping added.
pub(crate) fn antigravity_name_to_client(name: &[u8]) -> Vec<u8> {
    match name.strip_prefix(EXTERNAL_TOOL_PREFIX) {
        Some(base) if antigravity_collides(base) => base.to_vec(),
        _ => name.to_vec(),
    }
}

/// jsonStringValue: a string's value, any other value's raw JSON, or the fallback.
pub(crate) fn json_string_value(value: &Res<'_>, fallback: &[u8]) -> Vec<u8> {
    if !value.exists() {
        fallback.to_vec()
    } else if value.kind == Kind::String {
        string(value)
    } else {
        value.raw.to_vec()
    }
}

/// copyNumber: the raw value when it exists.
fn copy_raw(out: &mut Vec<u8>, path: &str, value: &Res<'_>) {
    if value.exists() {
        gj::set_raw(out, path, &value.raw);
    }
}

/// openAIChatContentText.
fn chat_content_text(content: &Res<'_>) -> Vec<u8> {
    if content.kind == Kind::String {
        return string(content);
    }
    if content.is_object() {
        return string(&content.get("text"));
    }
    let mut out = vec![];
    if content.is_array() {
        content.each(|_, part| {
            out.extend_from_slice(&part.get("text").bytes());
            true
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn antigravity_names_round_trip_only_colliding_tools() {
        assert_eq!(antigravity_name_to_upstream(b"read_file"), b"external_read_file");
        assert_eq!(antigravity_name_to_upstream(b"Read_File"), b"Read_File");
        assert_eq!(antigravity_name_to_client(b"external_execute_code"), b"execute_code");
        assert_eq!(antigravity_name_to_client(b"external_other"), b"external_other");
        assert!(is_antigravity("Gemini-AntiGravity-x".as_bytes()));
        assert!(!is_antigravity(b"anti-gravity"));
    }

    #[test]
    fn data_urls_parse_like_go() {
        assert_eq!(
            parse_data_url(b"data: image/png;BASE64,AA"),
            Some((&b" image/png"[..], &b"AA"[..]))
        );
        assert_eq!(
            parse_data_url("data:a/b;ba\u{17f}e64,x".as_bytes()),
            Some((&b"a/b"[..], &b"x"[..]))
        );
        assert_eq!(parse_data_url(b"data:a/b;charset=x;base64,x"), None);
        assert_eq!(parse_data_url(b"data: ;base64,x"), None);
        assert_eq!(parse_data_url(b"data:a/b;base64,"), None);
    }
}
