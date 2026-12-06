//! Source: prep-cook/cooker 546ca49d crates/ck-translate/src/gemini_gemini.rs
//! Native Gemini turn normalization and default safety policy, shared by adapters.
use crate::json::{self as gj, Res};

/// gemini/common.DefaultSafetySettings as json.Marshal writes it.
const DEFAULT_SAFETY_SETTINGS: &[u8] = br#"[{"category":"HARM_CATEGORY_HARASSMENT","threshold":"OFF"},{"category":"HARM_CATEGORY_HATE_SPEECH","threshold":"OFF"},{"category":"HARM_CATEGORY_SEXUALLY_EXPLICIT","threshold":"OFF"},{"category":"HARM_CATEGORY_DANGEROUS_CONTENT","threshold":"OFF"},{"category":"HARM_CATEGORY_CIVIC_INTEGRITY","threshold":"BLOCK_NONE"}]"#;

/// gemini/common.AttachDefaultSafetySettings: adds the defaults when `path` is absent.
pub(crate) fn attach_default_safety_settings(mut raw: Vec<u8>, path: &str) -> Vec<u8> {
    if !gj::get(&raw, path).exists() {
        gj::set_raw(&mut raw, path, DEFAULT_SAFETY_SETTINGS);
    }
    raw
}

/// common.ContentHasGeminiFunctionResponse.
pub(crate) fn has_function_response(content: &[u8]) -> bool {
    let mut found = false;
    gj::get(content, "parts").each(|_, part| {
        found = part.get("functionResponse").exists() || part.get("function_response").exists();
        !found
    });
    found
}

fn next_role(previous: &[u8]) -> &'static [u8] {
    if previous.is_empty() || previous == b"model" {
        b"user"
    } else {
        b"model"
    }
}

/// The role a content keeps or is given: valid roles stay, function responses are user
/// turns, anything else alternates from the previous role.
fn fixed_role(content: &Res<'_>, previous: &[u8]) -> Option<Vec<u8>> {
    let role = content.get("role").bytes();
    if role.as_ref() == b"user" || role.as_ref() == b"model" {
        return None;
    }
    Some(if has_function_response(&content.raw) {
        b"user".to_vec()
    } else {
        next_role(previous).to_vec()
    })
}

pub(crate) fn normalize_contents(input: &[u8]) -> Vec<u8> {
    let contents = if input.is_empty() {
        Res::default()
    } else {
        gj::get(input, "contents")
    };
    if !contents.exists() {
        return input.to_vec();
    }
    let mut out = input.to_vec();
    let mut previous: Vec<u8> = vec![];
    if contents.is_array() {
        let mut changed = false;
        contents.each(|_, content| {
            let role = fixed_role(&content, &previous);
            changed |= role.is_some();
            previous = role.unwrap_or_else(|| content.get("role").bytes().into_owned());
            true
        });
        if changed {
            previous.clear();
            let mut items = vec![];
            contents.each(|_, content| {
                let mut item = content.raw.to_vec();
                let role = match fixed_role(&content, &previous) {
                    Some(role) => {
                        gj::set_str(&mut item, "role", &role);
                        role
                    }
                    None => content.get("role").bytes().into_owned(),
                };
                previous = role;
                items.push(item);
                true
            });
            gj::set_raw(&mut out, "contents", gj::join(&items));
        }
    } else {
        let mut index = 0;
        contents.each(|_, content| {
            let role = match fixed_role(&content, &previous) {
                Some(role) => {
                    gj::set_str(&mut out, &format!("contents.{index}.role"), &role);
                    role
                }
                None => content.get("role").bytes().into_owned(),
            };
            previous = role;
            index += 1;
            true
        });
    }

    crate::signature::sanitize_gemini_request_thought_signatures(&out, "contents")
}
