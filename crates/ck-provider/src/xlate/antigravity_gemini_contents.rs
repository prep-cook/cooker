use std::collections::VecDeque;

use crate::json::{self as gj, GoValue, Res};
use crate::signature::{BlockKind, Provider};
use crate::xlate::antigravity_claude::provider_compatible;
use crate::xlate::common::trim_space;

// ---------------------------------------------------------------------------------------
// Function response grouping (fixCLIToolResponse)

/// normalizeAntigravityInlineDataPart: an inline image part in canonical form; a missing
/// MIME type defaults to `image/png`.
fn inline_data_part(part: &Res<'_>) -> Option<Vec<u8>> {
    let mut inline = part.get("inlineData");
    if !inline.exists() {
        inline = part.get("inline_data");
    }
    if !inline.exists() {
        return None;
    }
    let data = inline.get("data").bytes();
    if data.is_empty() {
        return None;
    }
    let mut mime = inline.get("mimeType").bytes();
    if mime.is_empty() {
        mime = inline.get("mime_type").bytes();
    }
    let mut out = br#"{"inlineData":{"mimeType":"","data":""}}"#.to_vec();
    gj::set_str(
        &mut out,
        "inlineData.mimeType",
        if mime.is_empty() { &b"image/png"[..] } else { &mime },
    );
    gj::set_str(&mut out, "inlineData.data", &data);
    Some(out)
}

/// Appends `images` to `functionResponse.parts` as `sjson.SetRawBytes` of `parts.-1` for
/// each would, rebuilding the array once instead of once per image.
fn attach_images(response: &mut Vec<u8>, images: &[Vec<u8>]) {
    const APPEND: &str = "functionResponse.parts.-1";
    let Some((first, rest)) = images.split_first() else {
        return;
    };
    // The first append creates the array where there is none.
    gj::set_raw(response, APPEND, first);
    let Some(last) = rest.last() else {
        return;
    };
    let parts = gj::get(response, "functionResponse.parts");
    if !parts.is_array() {
        // Every later append would replace the one `-1` member the first one wrote.
        gj::set_raw(response, APPEND, last);
        return;
    }
    let mut joined = parts.raw[..parts.raw.len() - 1].to_vec();
    for image in rest {
        joined.push(b',');
        joined.extend_from_slice(image);
    }
    joined.push(b']');
    gj::set_raw(response, "functionResponse.parts", joined);
}

/// collectFunctionResponsesWithSiblingInlineData: the function-response parts, with each
/// sibling inline image attached to the nearest preceding response (leading images go to
/// the first one).
fn collect_function_responses(parts: &Res<'_>) -> Vec<Vec<u8>> {
    // Each response with its images.
    let mut responses: Vec<(Vec<u8>, Vec<Vec<u8>>)> = vec![];
    let mut leading: Vec<Vec<u8>> = vec![];
    parts.each(|_, part| {
        if part.get("functionResponse").exists() {
            responses.push((part.raw.to_vec(), std::mem::take(&mut leading)));
            return true;
        }
        if let Some(image) = inline_data_part(&part) {
            match responses.last_mut() {
                Some((_, images)) => images.push(image),
                None => leading.push(image),
            }
        }
        true
    });
    responses
        .into_iter()
        .map(|(mut response, images)| {
            attach_images(&mut response, &images);
            response
        })
        .collect()
}

/// parseFunctionResponseRaw: a valid response object (with `fallback` for an empty
/// name), else a minimal response rebuilt from what can be read.
fn function_response_raw(response: &[u8], fallback: &[u8]) -> Vec<u8> {
    let parsed = gj::parse(response);
    if parsed.is_object() && gj::valid(&parsed.raw) {
        let mut raw = parsed.raw.to_vec();
        if trim_space(&parsed.get("functionResponse.name").bytes()).is_empty() && !fallback.is_empty() {
            gj::set_str(&mut raw, "functionResponse.name", fallback);
        }
        return raw;
    }
    let mut out = br#"{"functionResponse":{"name":"","response":{"result":""}}}"#.to_vec();
    let function_response = parsed.get("functionResponse");
    if function_response.exists() {
        let mut name = function_response.get("name").bytes().into_owned();
        if trim_space(&name).is_empty() {
            name = fallback.to_vec();
        }
        gj::set_str(&mut out, "functionResponse.name", &name);
        gj::set_str(
            &mut out,
            "functionResponse.response.result",
            function_response.get("response").bytes(),
        );
        let id = function_response.get("id").bytes();
        if !id.is_empty() {
            gj::set_str(&mut out, "functionResponse.id", &id);
        }
        return out;
    }
    gj::set_str(
        &mut out,
        "functionResponse.name",
        if fallback.is_empty() { b"unknown" } else { fallback },
    );
    gj::set_str(&mut out, "functionResponse.response.result", parsed.bytes());
    out
}

/// fixCLIToolResponse: function responses leave their contents and follow the model turn
/// whose calls they answer (oldest pending group first) as one `function` content.
/// Contents that are not objects are dropped. `None` when there are no contents.
/// `keep_unmatched`: a response no call takes leaves the request as the caller wrote it.
pub(crate) fn fix_cli_tool_response(input: &[u8], keep_unmatched: bool) -> Option<Vec<u8>> {
    let contents = gj::get(input, "request.contents");
    if !contents.exists() {
        return None;
    }
    let mut grouping = false;
    let mut all_objects = true;
    contents.each(|_, content| {
        if !content.is_object() {
            all_objects = false;
            return true;
        }
        content.get("parts").each(|_, part| {
            grouping = part.get("functionResponse").exists();
            !grouping
        });
        !grouping
    });
    if contents.is_array() && all_objects && !grouping {
        return Some(input.to_vec());
    }
    let mut items: Vec<Vec<u8>> = vec![];
    let mut pending: VecDeque<Vec<Vec<u8>>> = VecDeque::new();
    let mut collected: VecDeque<Vec<u8>> = VecDeque::new();
    let append = |items: &mut Vec<Vec<u8>>, responses: Vec<Vec<u8>>, names: &[Vec<u8>]| {
        let parts: Vec<Vec<u8>> = responses
            .iter()
            .zip(names)
            .map(|(response, name)| function_response_raw(response, name))
            .collect();
        if !parts.is_empty() {
            let mut content = br#"{"parts":[],"role":"function"}"#.to_vec();
            gj::set_raw(&mut content, "parts", gj::join(&parts));
            items.push(content);
        }
    };
    contents.each(|_, value| {
        let parts = value.get("parts");
        let responses = collect_function_responses(&parts);
        if !responses.is_empty() {
            collected.extend(responses);
            while let Some(group) = pending.front()
                && collected.len() >= group.len()
            {
                let group = pending.pop_front().unwrap_or_default();
                let taken = collected.drain(..group.len()).collect();
                append(&mut items, taken, &group);
            }
            return true;
        }
        if !value.is_object() {
            return true;
        }
        items.push(value.raw.to_vec());
        if value.get("role").bytes().as_ref() == b"model" {
            let mut calls = vec![];
            parts.each(|_, part| {
                if part.get("functionCall").exists() {
                    calls.push(part.get("functionCall.name").bytes().into_owned());
                }
                true
            });
            if !calls.is_empty() {
                pending.push_back(calls);
            }
        }
        true
    });
    for group in pending {
        if collected.len() >= group.len() {
            let taken = collected.drain(..group.len()).collect();
            append(&mut items, taken, &group);
        }
    }
    let mut out = input.to_vec();
    if !keep_unmatched || collected.is_empty() {
        gj::set_raw(&mut out, "request.contents", gj::join(&items));
    }
    Some(out)
}

// ---------------------------------------------------------------------------------------
// Claude thinking signatures (SanitizeAntigravityClaudeGeminiRequestSignatures)

/// Where a part can carry a thought signature.
const SIGNATURE_PATHS: [&[&str]; 7] = [
    &["thoughtSignature"],
    &["thought_signature"],
    &["functionCall", "thoughtSignature"],
    &["functionCall", "thought_signature"],
    &["functionResponse", "thoughtSignature"],
    &["functionResponse", "thought_signature"],
    &["extra_content", "google", "thought_signature"],
];

type GoMap = std::collections::BTreeMap<String, GoValue>;

fn string_at(part: &GoMap, path: &[&str]) -> Option<String> {
    let (last, parents) = path.split_last()?;
    let mut current = part;
    for key in parents {
        match current.get(*key) {
            Some(GoValue::Object(next)) => current = next,
            _ => return None,
        }
    }
    match current.get(*last) {
        Some(GoValue::String(s)) => Some(s.clone()),
        _ => None,
    }
}

fn delete_at(part: &mut GoMap, path: &[&str]) {
    let Some((last, parents)) = path.split_last() else {
        return;
    };
    let mut current = part;
    for key in parents {
        match current.get_mut(*key) {
            Some(GoValue::Object(next)) => current = next,
            _ => return,
        }
    }
    current.remove(*last);
}

/// antigravityClaudeGeminiPartHasThoughtSignatureKeyInRaw: a signature key on any object
/// at any depth (which covers every fixed signature path too).
fn has_signature_key(value: &Res<'_>) -> bool {
    let mut found = false;
    if value.is_object() {
        value.each(|key, item| {
            found =
                matches!(key.bytes().as_ref(), b"thoughtSignature" | b"thought_signature") || has_signature_key(&item);
            !found
        });
    } else if value.is_array() {
        value.each(|_, item| {
            found = has_signature_key(&item);
            !found
        });
    }
    found
}

/// What happens to one part.
enum PartFate {
    Keep,
    Drop,
    /// The re-marshaled part, and whether it differs from the part as sent. An unchanged part
    /// keeps its raw bytes unless another part of its content changes.
    Rewrite(GoValue, bool),
}

/// SanitizeAntigravityClaudeGeminiRequestSignatures for one part, except that a thinking part's
/// valid Claude signature goes upstream as the client holds it (Settled 68): only the legacy
/// `<group>#` prefix comes off, and it moves to the part's own `thoughtSignature`. CLIProxyAPI
/// re-wraps the single-layer form (`antigravity_gemini_request.go:419-441`). Other signatures,
/// a function call's included, are removed: no producer proves who minted them.
fn sanitize_part(part: &Res<'_>, model_turn: bool) -> PartFate {
    // A json.Decoder into map[string]any: anything but an object fails and is kept.
    let Some(Ok(mut map)) = GoValue::parse(&part.raw).map(GoValue::into_object) else {
        return PartFate::Keep;
    };
    let signature = SIGNATURE_PATHS.iter().find_map(|p| string_at(&map, p));
    let has_key = signature.is_some() || has_signature_key(part);
    let sent = map.clone();
    for path in SIGNATURE_PATHS {
        delete_at(&mut map, path);
    }
    let stripped = |map: GoMap| {
        if has_key {
            PartFate::Rewrite(GoValue::Object(map), true)
        } else {
            PartFate::Keep
        }
    };
    let response = map.contains_key("functionResponse") || map.contains_key("function_response");
    let thought = map.get("thought") == Some(&GoValue::Bool(true));
    if !model_turn || response || !thought {
        return stripped(map);
    }
    let raw = signature.as_deref().unwrap_or_default().as_bytes();
    let kept = String::from_utf8(provider_compatible(Provider::Claude, raw, BlockKind::Unknown)).unwrap_or_default();
    let text = match map.get("text") {
        Some(GoValue::String(t)) => t.as_str(),
        _ => "",
    };
    if kept.is_empty() || trim_space(text.as_bytes()).is_empty() {
        return PartFate::Drop;
    }
    map.insert("thoughtSignature".into(), GoValue::String(kept));
    // A moved signature changes the part even when its value does not.
    let changed = map != sent;
    PartFate::Rewrite(GoValue::Object(map), changed)
}

/// SanitizeAntigravityClaudeGeminiRequestSignatures: model thinking parts keep a valid Claude
/// signature ([`sanitize_part`]); thinking without one, or without text, is dropped; other
/// signature fields are removed and contents left without parts are dropped.
pub(crate) fn sanitize_claude_signatures(raw: Vec<u8>) -> Vec<u8> {
    let contents = gj::get(&raw, "request.contents");
    if !contents.is_array() {
        return raw;
    }
    let mut changed = false;
    let mut items = vec![];
    for content in contents.array() {
        let parts = content.get("parts");
        if !parts.is_array() {
            items.push(content.raw.to_vec());
            continue;
        }
        let model_turn = content.get("role").bytes().as_ref() == b"model";
        let mut content_changed = false;
        let mut kept = vec![];
        for part in parts.array() {
            match sanitize_part(&part, model_turn) {
                PartFate::Keep => kept.push(part.raw.to_vec()),
                PartFate::Drop => content_changed = true,
                PartFate::Rewrite(value, changed) => {
                    content_changed |= changed;
                    kept.push(value.marshal());
                }
            }
        }
        changed |= content_changed;
        if kept.is_empty() {
            changed = true;
            continue;
        }
        let mut content_json = content.raw.to_vec();
        if content_changed {
            gj::set_raw(&mut content_json, "parts", gj::join(&kept));
        }
        items.push(content_json);
    }
    if !changed {
        return raw;
    }
    let mut out = raw.clone();
    gj::set_raw(&mut out, "request.contents", gj::join(&items));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn images_join_the_response_as_one_append_each_would() {
        for response in [
            r#"{"functionResponse":{"name":"f"}}"#,
            r#"{"functionResponse":{"name":"f","parts":[ {"n":0} ]}}"#,
            r#"{"functionResponse":{"name":"f","parts":[]}}"#,
            r#"{"functionResponse":{"name":"f","parts":{"n":0}}}"#,
            r#"{"functionResponse":"f"}"#,
            r#"{"functionResponse":[1]}"#,
        ] {
            let images = [1, 2, 3].map(|n| format!(r#"{{"n":{n}}}"#).into_bytes());
            let mut want = response.as_bytes().to_vec();
            for image in &images {
                gj::set_raw(&mut want, "functionResponse.parts.-1", image);
            }
            let mut got = response.as_bytes().to_vec();
            attach_images(&mut got, &images);
            assert_eq!(
                String::from_utf8_lossy(&got),
                String::from_utf8_lossy(&want),
                "{response}"
            );
        }
    }

    #[test]
    fn many_sibling_images_reach_one_response() {
        const IMAGES: usize = 60_000;
        let image = r#"{"inlineData":{"mimeType":"image/png","data":"AAAA"}}"#;
        let body = format!(
            r#"{{"request":{{"contents":[{{"role":"model","parts":[{{"functionCall":{{"name":"f"}}}}]}},{{"role":"user","parts":[{{"functionResponse":{{"name":"f","response":{{}}}}}},{}]}}]}}}}"#,
            vec![image; IMAGES].join(",")
        );
        let out = fix_cli_tool_response(body.as_bytes(), false).unwrap();
        let images = gj::get(&out, "request.contents.1.parts.0.functionResponse.parts").array();
        assert_eq!(images.len(), IMAGES);
        assert_eq!(images[IMAGES - 1].raw(), image.as_bytes());
    }
}
