//! Steps of the Gemini request normalisation the Antigravity translators use.

use crate::json::{self as gj, Kind, Res};
use crate::xlate::common::trim_space;

/// common.GeminiTokenCountJSON (Go's GeminiTokenCount).
pub(crate) fn token_count(count: i64) -> Vec<u8> {
    format!(r#"{{"totalTokens":{count},"promptTokensDetails":[{{"modality":"TEXT","tokenCount":{count}}}]}}"#)
        .into_bytes()
}

pub(crate) use crate::gemini_payload::{attach_default_safety_settings, has_function_response};

/// Copy stop sequences without changing which strings the client supplied.
pub(crate) fn set_stop_sequence_array(out: &mut Vec<u8>, stop: &Res<'_>) {
    if !stop.is_array() || !gj::valid(&stop.raw) {
        return;
    }
    let stops = stop.array();
    if stops.iter().all(|s| s.kind == Kind::String) {
        let strings: Vec<_> = stops.iter().map(|s| s.s.as_ref()).collect();
        gj::set_strs(out, "request.generationConfig.stopSequences", &strings);
    }
}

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

/// The raw parts of a content.
pub(crate) fn raw_parts(content: &[u8]) -> Vec<Vec<u8>> {
    let mut parts = vec![];
    gj::get(content, "parts").each(|_, part| {
        parts.push(part.raw.to_vec());
        true
    });
    parts
}

/// Writes the parts collected for a run of turns into its first turn, the last of `turns`.
/// Collecting them and writing once keeps a run linear.
pub(crate) fn set_run_parts(turns: &mut [Vec<u8>], parts: Vec<Vec<u8>>) {
    if let Some(turn) = turns.last_mut()
        && !parts.is_empty()
    {
        gj::set_raw(turn, "parts", gj::join(&parts));
    }
}

/// common.MergeAdjacentGeminiContents: drops contents without parts and merges
/// consecutive user turns (reordering the merged parts).
pub(crate) fn merge_adjacent_contents(contents: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    if contents.len() <= 1 {
        return contents;
    }
    let mut merged: Vec<Vec<u8>> = vec![];
    // The parts of the user turn at the end of `merged`, once another one joins it.
    let mut run: Vec<Vec<u8>> = vec![];
    let mut user_open = false;
    for content in contents {
        if content.is_empty() {
            continue;
        }
        let user = gj::get(&content, "role").bytes().as_ref() == b"user";
        let parts = gj::get(&content, "parts");
        if !parts.is_array() || parts.array().is_empty() {
            continue;
        }
        if user && user_open {
            if run.is_empty() {
                run = merged.last().map(|turn| raw_parts(turn)).unwrap_or_default();
            }
            run.extend(raw_parts(&content));
            continue;
        }
        set_run_parts(&mut merged, reorder_user_parts(std::mem::take(&mut run)));
        user_open = user;
        merged.push(content);
    }
    set_run_parts(&mut merged, reorder_user_parts(run));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_user_run_is_merged_and_reordered() {
        const TURNS: usize = 30_000;
        let mut contents = vec![br#"{"role":"user","parts":[{"functionResponse":{"name":"f"}}]}"#.to_vec()];
        contents.extend((0..TURNS).map(|i| format!(r#"{{"role":"user","parts":[{{"text":"{i}"}}]}}"#).into_bytes()));
        let merged = merge_adjacent_contents(contents);
        assert_eq!(merged.len(), 1);
        let parts = raw_parts(&merged[0]);
        assert_eq!(parts.len(), TURNS + 1);
        assert_eq!(parts[0], br#"{"text":"0"}"#);
        assert!(gj::get(&parts[TURNS], "functionResponse").exists());
    }
}
