//! Steps of the Gemini to Chat response conversion the Antigravity translators use.

use crate::codec::gemini::response::FinishCause;
use crate::json::{self as gj, Res};
use crate::xlate::{
    Error, ResponseCtx,
    common::{self, now_nanos, restore_sanitized_tool_name},
};
use std::sync::atomic::{AtomicU64, Ordering};

/// functionCallIDCounter.
static FUNCTION_CALL_IDS: AtomicU64 = AtomicU64::new(0);

/// `<name>-<unix nanos>-<process counter>`.
pub(crate) fn function_call_id(name: &[u8]) -> Vec<u8> {
    let n = FUNCTION_CALL_IDS.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    [name, format!("-{}-{n}", now_nanos()).as_bytes()].concat()
}

/// Model, creation time, response ID and usage shared by every choice of a chunk.
/// `created` keeps the last parsed `createTime` when the current one does not parse, and is
/// the present time when none ever did.
pub(crate) fn base(raw: &[u8], template: &[u8], created: &mut i64) -> Vec<u8> {
    let mut out = template.to_vec();
    let version = gj::get(raw, "modelVersion");
    if version.exists() {
        gj::set_str(&mut out, "model", version.bytes());
    }
    let create_time = gj::get(raw, "createTime");
    if create_time.exists()
        && let Some(t) = common::parse_rfc3339_unix(&create_time.bytes())
    {
        *created = t;
    }
    if *created == 0 {
        *created = common::now_unix();
    }
    gj::set_int(&mut out, "created", *created);
    let id = gj::get(raw, "responseId");
    if id.exists() {
        gj::set_str(&mut out, "id", id.bytes());
    }
    let usage = gj::get(raw, "usageMetadata");
    if usage.exists() {
        set_usage(&mut out, &usage);
    }
    out
}

pub(crate) fn set_usage(t: &mut Vec<u8>, usage: &Res<'_>) {
    let cached = usage.get("cachedContentTokenCount").int();
    let thoughts = usage.get("thoughtsTokenCount").int();
    gj::set_int(
        t,
        "usage.completion_tokens",
        usage.get("candidatesTokenCount").int().wrapping_add(thoughts),
    );
    let total = usage.get("totalTokenCount");
    if total.exists() {
        gj::set_int(t, "usage.total_tokens", total.int());
    }
    let prompt = usage
        .get("promptTokenCount")
        .int()
        .wrapping_add(usage.get("toolUsePromptTokenCount").int());
    gj::set_int(t, "usage.prompt_tokens", prompt);
    if thoughts > 0 {
        gj::set_int(t, "usage.completion_tokens_details.reasoning_tokens", thoughts);
    }
    if cached > 0 {
        gj::set_int(t, "usage.prompt_tokens_details.cached_tokens", cached);
    }
}

/// The part's text: `text`, or a transcription's text when there is none.
pub(crate) fn part_text<'a>(part: &Res<'a>) -> Res<'a> {
    let text = part.get("text");
    let transcription = part.get("audioTranscription");
    if transcription.exists() && !text.exists() {
        return transcription.get("text");
    }
    text
}

pub(crate) fn inline_data<'a>(part: &Res<'a>) -> Res<'a> {
    let data = part.get("inlineData");
    if data.exists() { data } else { part.get("inline_data") }
}

/// The data URL for an inline-data part, or `None` without data.
pub(crate) fn image_url(data: &Res<'_>) -> Option<Vec<u8>> {
    let payload = data.get("data").bytes();
    if payload.is_empty() {
        return None;
    }
    let mut mime = data.get("mimeType").bytes().into_owned();
    if mime.is_empty() {
        mime = data.get("mime_type").bytes().into_owned();
    }
    if mime.is_empty() {
        mime = b"image/png".to_vec();
    }
    Some([&b"data:"[..], &mime, b";base64,", &payload].concat())
}

pub(crate) fn image_payload(index: usize, url: &[u8]) -> Vec<u8> {
    let mut payload = br#"{"type":"image_url","image_url":{"url":""}}"#.to_vec();
    gj::set_int(&mut payload, "index", index as i64);
    gj::set_str(&mut payload, "image_url.url", url);
    payload
}

/// ConvertGeminiResponseToOpenAINonStream.
pub fn non_stream(ctx: &ResponseCtx<'_>, raw: &[u8]) -> Result<Vec<u8>, Error> {
    let mut created = 0;
    let mut out = base(
        raw,
        br#"{"id":"","object":"chat.completion","created":123456,"model":"model","choices":[]}"#,
        &mut created,
    );
    let candidates = gj::get(raw, "candidates");
    if !candidates.is_array() || !candidates.get("0").exists() {
        let response = gj::parse(raw);
        if crate::gemini_stream::prompt_blocked(&response) {
            let choice = br#"[{"index":0,"message":{"role":"assistant","content":""},"finish_reason":"content_filter","native_finish_reason":""}]"#;
            gj::set_raw(&mut out, "choices", choice);
            gj::set_str(
                &mut out,
                "choices.0.native_finish_reason",
                response.get("promptFeedback.blockReason").bytes(),
            );
        }
        return Ok(out);
    }
    let names = common::sanitized_tool_name_map(ctx.original_request);
    let mut choices = vec![];
    candidates.each(|_, candidate| {
        let mut choice = br#"{"index":0,"message":{"role":"assistant","content":null,"reasoning_content":null,"tool_calls":null},"finish_reason":null,"native_finish_reason":null}"#.to_vec();
        gj::set_int(&mut choice, "index", candidate.get("index").int());
        let parts = candidate.get("content.parts");
        let mut has_call = false;
        if parts.is_array() {
            let (mut calls, mut images) = (vec![], vec![]);
            let (mut text, mut reasoning) = (None::<Vec<u8>>, None::<Vec<u8>>);
            for part in parts.array() {
                let part_text = part_text(&part);
                let call = part.get("functionCall");
                let data = inline_data(&part);
                if part_text.exists() {
                    let target = if part.get("thought").bool() { &mut reasoning } else { &mut text };
                    target.get_or_insert_default().extend_from_slice(&part_text.bytes());
                } else if call.exists() {
                    has_call = true;
                    let name = restore_sanitized_tool_name(names.as_ref(), &call.get("name").bytes());
                    let mut item = br#"{"id":"","type":"function","function":{"name":"","arguments":""}}"#.to_vec();
                    gj::set_str(&mut item, "id", function_call_id(&name));
                    gj::set_str(&mut item, "function.name", &name);
                    let args = call.get("args");
                    if args.exists() {
                        gj::set_str(&mut item, "function.arguments", &args.raw);
                    }
                    calls.push(item);
                } else if data.exists()
                    && let Some(url) = image_url(&data)
                {
                    images.push(image_payload(images.len(), &url));
                }
            }
            if let Some(text) = text {
                gj::set_str(&mut choice, "message.content", text);
            }
            if let Some(reasoning) = reasoning {
                gj::set_str(&mut choice, "message.reasoning_content", reasoning);
            }
            if !calls.is_empty() {
                gj::set_raw(&mut choice, "message.tool_calls", gj::join(&calls));
            }
            if !images.is_empty() {
                gj::set_raw(&mut choice, "message.images", gj::join(&images));
            }
        }
        let finish = candidate.get("finishReason").bytes();
        if !finish.is_empty() || has_call {
            let reason = FinishCause::from_wire(&finish).chat(has_call);
            gj::set_str(&mut choice, "finish_reason", reason);
            gj::set_str(&mut choice, "native_finish_reason", if finish.is_empty() { reason.as_bytes() } else { &finish });
        }
        choices.push(choice);
        true
    });
    gj::set_items(&mut out, "choices", &choices);
    Ok(out)
}
