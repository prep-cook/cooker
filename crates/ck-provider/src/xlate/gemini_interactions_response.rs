//! Interactions responses -> Gemini responses, and a Gemini part as Interactions steps for
//! the request of a Gemini client (internal/translator/gemini/interactions:
//! interactions_gemini_response.go and the stream half of interactions_gemini_common.go).

use std::collections::HashMap;

use crate::json::{self as gj, Kind, Res};

use crate::xlate::common::{now_nanos, trim_space};
use crate::xlate::gemini_gemini::{set_function_response_raw, set_function_response_result};
use crate::xlate::gemini_interactions::{
    content_part_to_gemini, first_existing, inline_to_interactions_content, text_part,
};
use crate::xlate::stream::GoStream;
use crate::xlate::{Error, ResponseCtx};

mod to_gemini;

#[cfg(test)]
use to_gemini::*;

pub(crate) use to_gemini::{interactions_to_gemini_non_stream, interactions_to_gemini_stream};

/// firstNonEmptyInteractionString: the first value that is not blank, as is.
fn first_nonblank(values: &[&[u8]]) -> Vec<u8> {
    values
        .iter()
        .find(|v| !trim_space(v).is_empty())
        .map(|v| v.to_vec())
        .unwrap_or_default()
}

/// interactionsThoughtSignature: the first non-blank signature field, trimmed.
fn thought_signature(part: &Res<'_>) -> Vec<u8> {
    [
        "thoughtSignature",
        "thought_signature",
        "extra_content.google.thought_signature",
    ]
    .iter()
    .map(|p| trim_space(&part.get(*p).bytes()).to_vec())
    .find(|s| !s.is_empty())
    .unwrap_or_default()
}

// ---------------------------------------------------------------------------------------
// Gemini parts -> Interactions steps

/// geminiThoughtStepJSON.
fn thought_step(signature: &[u8], text: &[u8]) -> Vec<u8> {
    let mut step = br#"{"type":"thought"}"#.to_vec();
    if !signature.is_empty() {
        gj::set_str(&mut step, "signature", signature);
    }
    if !text.is_empty() {
        let mut item = br#"{"text":""}"#.to_vec();
        gj::set_str(&mut item, "text", text);
        gj::set_items(&mut step, "content", &[item]);
    }
    step
}

/// A model_output step holding one content item, then the part's signature as a thought.
fn output_steps(item: Vec<u8>, signature: &[u8]) -> Vec<Vec<u8>> {
    let mut step = br#"{"type":"model_output","content":[]}"#.to_vec();
    gj::set_items(&mut step, "content", &[item]);
    let mut steps = vec![step];
    if !signature.is_empty() {
        steps.push(thought_step(signature, b""));
    }
    steps
}

/// The `id`, else `call_id`, of a Gemini function part as `call_id`.
fn set_call_id(step: &mut Vec<u8>, part: &Res<'_>) {
    let id = first_existing(part, &["id", "call_id"]);
    if id.exists() {
        gj::set_str(step, "call_id", id.bytes());
    }
}

/// geminiPartToInteractionsSteps.
pub(crate) fn part_to_steps(part: &Res<'_>) -> Vec<Vec<u8>> {
    let signature = thought_signature(part);
    let call = part.get("functionCall");
    if call.exists() {
        let mut steps = vec![];
        if !signature.is_empty() {
            steps.push(thought_step(&signature, b""));
        }
        let mut step = br#"{"type":"function_call","name":"","arguments":{}}"#.to_vec();
        gj::set_str(&mut step, "name", call.get("name").bytes());
        set_call_id(&mut step, &call);
        let args = call.get("args");
        if args.exists() {
            gj::set_raw(&mut step, "arguments", &args.raw);
        }
        steps.push(step);
        return steps;
    }
    let result = part.get("functionResponse");
    if result.exists() {
        let mut step = br#"{"type":"function_result","name":"","result":{}}"#.to_vec();
        gj::set_str(&mut step, "name", result.get("name").bytes());
        set_call_id(&mut step, &result);
        let response = result.get("response");
        if response.exists() {
            gj::set_raw(&mut step, "result", &response.raw);
        }
        return vec![step];
    }
    let text = part.get("text");
    if text.exists() {
        if part.get("thought").bool() {
            return vec![thought_step(&signature, &text.bytes())];
        }
        if text.bytes().is_empty() {
            return if signature.is_empty() {
                vec![]
            } else {
                vec![thought_step(&signature, b"")]
            };
        }
        let mut item = br#"{"text":""}"#.to_vec();
        gj::set_str(&mut item, "text", text.bytes());
        return output_steps(item, &signature);
    }
    let inline = part.get("inlineData");
    if inline.exists() {
        let mut mime = inline.get("mimeType").bytes().into_owned();
        if mime.is_empty() {
            mime = inline.get("mime_type").bytes().into_owned();
        }
        let item = inline_to_interactions_content(&mime, &inline.get("data").bytes());
        return output_steps(item, &signature);
    }
    let inline = part.get("inline_data");
    if inline.exists() {
        let item = inline_to_interactions_content(&inline.get("mime_type").bytes(), &inline.get("data").bytes());
        return output_steps(item, &signature);
    }
    if signature.is_empty() {
        vec![]
    } else {
        vec![thought_step(&signature, b"")]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_codes_map_like_go() {
        assert_eq!(gemini_error_status(b" 429 "), (429, "RESOURCE_EXHAUSTED"));
        assert_eq!(gemini_error_status(b"Rate_Limit_Exceeded"), (429, "RESOURCE_EXHAUSTED"));
        assert_eq!(gemini_error_status(b"+418"), (418, "INVALID_ARGUMENT"));
        assert_eq!(gemini_error_status(b"502"), (502, "INTERNAL"));
        assert_eq!(gemini_error_status(b"600"), (500, "INTERNAL"));
        assert_eq!(gemini_error_status(b"4_00"), (500, "INTERNAL"));
        assert_eq!(gemini_error_status(b""), (500, "INTERNAL"));
    }

    #[test]
    fn sse_payload_joins_data_lines() {
        assert_eq!(sse_payload(b"  {\"a\":1}\n"), b"{\"a\":1}");
        assert_eq!(
            sse_payload(b"event: x\ndata: a\r\n data:b \ndata: [DONE]\ndata:"),
            b"a\nb"
        );
        assert!(sse_payload(b" [DONE] ").is_empty());
    }
}
