// Source: moved from crates/ck-provider/src/xlate/gemini_gemini.rs (prep-cook/cooker 546ca49d crates/ck-translate/src/gemini_gemini.rs)
//! The items of `gemini_gemini` the Antigravity pairs reach (owner ruling 68-70: Antigravity keeps
//! its pair conversions as adapter internals; the other pair files go in step 2b).

use crate::json::{self as gj, Res};
use crate::xlate::common::trim_space;

/// common.GeminiTokenCountJSON (Go's GeminiTokenCount).
pub(crate) fn token_count(count: i64) -> Vec<u8> {
    format!(r#"{{"totalTokens":{count},"promptTokensDetails":[{{"modality":"TEXT","tokenCount":{count}}}]}}"#)
        .into_bytes()
}

pub(crate) use crate::gemini_payload::{attach_default_safety_settings, has_function_response};
/// common.ReorderGeminiUserParts: when text follows a function response, text parts move
/// ahead of the other parts.
pub(crate) fn reorder_user_parts(parts: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    let is_response = |p: &[u8]| gj::get(p, "functionResponse").exists() || gj::get(p, "function_response").exists();
    let mut seen_response = false;
    let mut trailing_text = false;
    for p in &parts {
        if is_response(p) {
            seen_response = true;
        } else if seen_response && gj::get(p, "text").exists() {
            trailing_text = true;
            break;
        }
    }
    if !seen_response || !trailing_text {
        return parts;
    }
    let (mut text, other): (Vec<_>, Vec<_>) = parts.into_iter().partition(|p| gj::get(p, "text").exists());
    text.extend(other);
    text
}

/// common.MergeAdjacentGeminiContents: drops contents without parts and merges
/// consecutive user turns (reordering the merged parts).
pub(crate) fn merge_adjacent_contents(contents: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    if contents.len() <= 1 {
        return contents;
    }
    let mut merged: Vec<Vec<u8>> = vec![];
    for content in contents {
        if content.is_empty() {
            continue;
        }
        let role = gj::get(&content, "role").bytes().into_owned();
        let parts = gj::get(&content, "parts");
        if !parts.is_array() || parts.array().is_empty() {
            continue;
        }
        if let Some(last) = merged.last_mut()
            && role == b"user"
            && gj::get(last, "role").bytes().as_ref() == b"user"
        {
            let mut combined: Vec<Vec<u8>> = gj::get(last, "parts").array().iter().map(|p| p.raw.to_vec()).collect();
            combined.extend(parts.array().iter().map(|p| p.raw.to_vec()));
            let combined = reorder_user_parts(combined);
            if let Ok(updated) = gj::try_set_raw(last, "parts", gj::join(&combined)) {
                *last = updated;
                continue;
            }
        }
        merged.push(content);
    }
    merged
}

/// common.ContainsJSONRef: any object key `$ref` holding a string, at any depth.
pub(crate) fn contains_json_ref(value: &Res<'_>) -> bool {
    if !value.is_object() && !value.is_array() {
        return false;
    }
    let object = value.is_object();
    let mut found = false;
    value.each(|key, child| {
        found = (object && key.bytes().as_ref() == b"$ref" && child.kind == crate::json::Kind::String)
            || contains_json_ref(&child);
        !found
    });
    found
}

/// common.SetGeminiFunctionResponseResult: raw JSON, or a string when it holds a
/// `$ref` (Gemini rejects those inside responses).
pub(crate) fn set_function_response_result(part: &mut Vec<u8>, path: &str, result: &Res<'_>) {
    if !result.exists() {
        gj::set_str(part, path, "");
    } else if contains_json_ref(result) {
        let target = if path.ends_with("response") {
            format!("{path}.result")
        } else {
            path.to_owned()
        };
        gj::set_str(part, &target, &result.raw);
    } else {
        gj::set_raw(part, path, &result.raw);
    }
}

/// common.SetGeminiFunctionResponseRaw.
pub(crate) fn set_function_response_raw(part: &mut Vec<u8>, path: &str, raw: &[u8]) {
    let trimmed = trim_space(raw);
    if trimmed.is_empty() {
        gj::set_str(part, path, "");
        return;
    }
    set_function_response_result(part, path, &gj::parse(trimmed));
}
