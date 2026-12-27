//! Tool choice, input calls and image references.

use super::*;

/// `normalizeXAIToolChoiceForTools`: without tools, `tool_choice` and
/// `parallel_tool_calls` go too.
pub(crate) fn normalize_tool_choice_for_tools(mut body: Vec<u8>) -> Vec<u8> {
    let tools = gj::get(&body, "tools");
    let mut has_tools = tools.is_array() && !tools.array().is_empty();
    if !has_tools {
        let input = gj::get(&body, "input");
        has_tools = input.is_array()
            && input.array().iter().any(|item| {
                let extra = item.get("tools");
                &*item.get("type").bytes() == b"additional_tools" && extra.is_array() && !extra.array().is_empty()
            });
    }
    if has_tools {
        return body;
    }
    for key in ["tools", "tool_choice", "parallel_tool_calls"] {
        if gj::get(&body, key).exists() {
            gj::delete(&mut body, key);
        }
    }
    body
}

/// `normalizeXAINamespaceToolChoiceWithFold`: namespaced function choices name the tool
/// actually sent (the dispatcher or the qualified name).
pub(super) fn normalize_namespace_tool_choice(mut body: Vec<u8>, fold: bool) -> Vec<u8> {
    if !gj::valid(&body) {
        return body;
    }
    let original = body.clone();
    let declared = function_tool_names(&body);
    let mut failed = false;
    let mut at = |choice: &Res<'_>| -> Option<Vec<u8>> {
        if !choice.is_object() || &*choice.get("type").bytes() != FUNCTION.as_bytes() {
            return None;
        }
        let namespace = text(&choice.get("namespace"));
        if namespace.is_empty() {
            return None;
        }
        let qualified = response::qualify(&namespace, &text(&choice.get("name")));
        let target = if declared.contains(namespace.as_bytes()) {
            namespace
        } else if declared.contains(qualified.as_bytes()) {
            qualified
        } else if fold {
            namespace
        } else {
            qualified
        };
        if target.is_empty() {
            return None;
        }
        let mut updated = choice.raw().to_vec();
        let done = gj::set_str(&mut updated, "name", target) && gj::delete(&mut updated, "namespace");
        failed |= !done;
        Some(updated)
    };
    let choice = gj::get(&body, "tool_choice");
    let renamed = at(&choice).map(|updated| (crate::kimi_edit::span(&choice), updated));
    drop(choice);
    crate::kimi_edit::splice(&mut body, renamed.into_iter().collect());
    response::edit_elements(&mut body, "tool_choice.tools", at);
    if failed { original } else { body }
}

/// `collectXAINamespaceToolRefsWithFold`.
pub(super) fn collect_namespace_refs(body: &[u8], fold: bool) -> NamespaceRefs {
    let mut refs = HashMap::new();
    let mut collect = |tools: &Res<'_>| {
        if !tools.is_array() {
            return;
        }
        for tool in tools.array() {
            if &*tool.get("type").bytes() != NAMESPACE.as_bytes() {
                continue;
            }
            let namespace = text(&tool.get("name"));
            if namespace.is_empty() {
                continue;
            }
            if fold {
                refs.insert(
                    namespace.clone(),
                    NamespaceRef {
                        namespace: namespace.clone(),
                        name: String::new(),
                        dispatcher: true,
                    },
                );
            }
            for nested in tool.get("tools").array() {
                let name = text(&nested.get("name"));
                let qualified = response::qualify(&namespace, &name);
                if qualified.is_empty() {
                    continue;
                }
                refs.insert(
                    qualified,
                    NamespaceRef {
                        namespace: namespace.clone(),
                        name,
                        dispatcher: false,
                    },
                );
            }
        }
    };
    collect(&gj::get(body, "tools"));
    let input = gj::get(body, "input");
    if input.is_array() {
        for item in input.array() {
            if &*item.get("type").bytes() == b"additional_tools" {
                collect(&item.get("tools"));
            }
        }
    }
    refs
}

/// `normalizeXAIInputCustomToolCalls`: custom tool history as function calls.
pub(super) fn normalize_input_custom_tool_calls(body: Vec<u8>) -> Vec<u8> {
    let input = gj::get(&body, "input");
    if !input.is_array() {
        return body;
    }
    let mut changed = false;
    let mut items = Vec::new();
    for item in input.array() {
        let normalized = match &*item.get("type").bytes() {
            b"custom_tool_call" => {
                let (call_id, name) = (text(&item.get("call_id")), text(&item.get("name")));
                if call_id.is_empty() || name.is_empty() {
                    changed = true;
                    continue;
                }
                let mut n = br#"{"type":"function_call"}"#.to_vec();
                gj::set_str(&mut n, "call_id", call_id);
                gj::set_str(&mut n, "name", name);
                gj::set_str(&mut n, "arguments", custom_tool_call_arguments(&item.get("input")));
                n
            }
            b"custom_tool_call_output" => {
                let call_id = text(&item.get("call_id"));
                if call_id.is_empty() {
                    changed = true;
                    continue;
                }
                let mut n = br#"{"type":"function_call_output"}"#.to_vec();
                gj::set_str(&mut n, "call_id", call_id);
                let output = item.get("output");
                let out = if !output.exists() {
                    Vec::new()
                } else if output.kind == Kind::String {
                    output.bytes().into_owned()
                } else {
                    output.raw().to_vec()
                };
                gj::set_str(&mut n, "output", out);
                n
            }
            _ => {
                items.push(item.raw().to_vec());
                continue;
            }
        };
        items.push(normalized);
        changed = true;
    }
    if !changed {
        return body;
    }
    gj::try_set_raw(&body, "input", response::marshal_raw(&items)).unwrap_or(body)
}

/// `xaiCustomToolCallArguments`.
fn custom_tool_call_arguments(input: &Res<'_>) -> Vec<u8> {
    if !input.exists() {
        return b"{}".to_vec();
    }
    if input.kind == Kind::String {
        let value = input.bytes();
        let trimmed = crate::meta_codex::go_trim_space(&value);
        if gj::valid(trimmed) {
            let parsed = gj::parse(trimmed);
            if parsed.is_object() {
                return parsed.raw().to_vec();
            }
        }
        let mut quoted = Vec::new();
        gj::marshal_str(&mut quoted, &value, true);
        return [b"{\"input\":".to_vec(), quoted, b"}".to_vec()].concat();
    }
    if input.is_object() {
        return input.raw().to_vec();
    }
    if !input.raw().is_empty() {
        return [b"{\"input\":", input.raw(), b"}"].concat();
    }
    b"{}".to_vec()
}

/// `normalizeXAIInputNamespaceToolCallsWithFold`: namespaced function-call history in
/// the form xAI saw it (a dispatcher call or the qualified name).
pub(super) fn normalize_input_namespace_tool_calls(mut body: Vec<u8>, fold: bool) -> Vec<u8> {
    if !gj::valid(&body) {
        return body;
    }
    let declared = function_tool_names(&body);
    response::edit_elements(&mut body, "input", |item| {
        if &*item.get("type").bytes() != b"function_call" {
            return None;
        }
        let namespace = text(&item.get("namespace"));
        let name = text(&item.get("name"));
        if namespace.is_empty() {
            return None;
        }
        let qualified = response::qualify(&namespace, &name);
        let folded = if declared.contains(namespace.as_bytes()) {
            true
        } else if declared.contains(qualified.as_bytes()) {
            false
        } else {
            fold
        };
        let mut updated = item.raw().to_vec();
        let done = if folded {
            // json.Marshal(map{"name", "arguments"}): sorted keys; raw JSON arguments are
            // compacted, anything else is a string.
            let raw_args = item.get("arguments").bytes().into_owned();
            let mut encoded = b"{".to_vec();
            if !raw_args.is_empty() {
                encoded.extend_from_slice(b"\"arguments\":");
                if gj::valid(&raw_args) {
                    encoded.extend(gj::compact(&raw_args, true));
                } else {
                    gj::marshal_str(&mut encoded, &raw_args, true);
                }
                encoded.push(b',');
            }
            encoded.extend_from_slice(b"\"name\":");
            gj::marshal_str(&mut encoded, name.as_bytes(), true);
            encoded.push(b'}');
            gj::set_str(&mut updated, "name", &namespace)
                && gj::set_str(&mut updated, "arguments", &encoded)
                && gj::delete(&mut updated, "namespace")
        } else {
            !qualified.is_empty()
                && gj::set_str(&mut updated, "name", &qualified)
                && gj::delete(&mut updated, "namespace")
        };
        done.then_some(updated)
    });
    body
}

/// `normalizeXAIImageRefs`: `image`, `images` and `reference_images` entries anywhere
/// in the payload use xAI's `url` field instead of OpenAI's `image_url`. Go re-encodes
/// the whole document when it changes anything.
pub(super) fn normalize_image_refs(body: Vec<u8>) -> Vec<u8> {
    // Escaped keys can name an image even when none of the literal markers appear.
    let markers: &[&[u8]] = &[br#""image""#, br#""images""#, br#""reference_images""#, br#"\u"#];
    if !markers
        .iter()
        .any(|marker| memchr::memmem::find(&body, marker).is_some())
        || !gj::valid(&body)
    {
        return body;
    }
    let Some(mut value) = GoValue::parse(&body) else {
        return body;
    };
    if !image_refs_value(&mut value) {
        return body;
    }
    value.marshal()
}

fn image_refs_value(value: &mut GoValue) -> bool {
    let mut changed = false;
    match value {
        GoValue::Object(map) => {
            for (key, child) in map.iter_mut() {
                match key.as_str() {
                    "image" => changed |= image_ref(child),
                    "images" | "reference_images" => {
                        if let GoValue::Array(refs) = child {
                            for r in refs.iter_mut() {
                                changed |= image_ref(r);
                            }
                        }
                    }
                    _ => {}
                }
                changed |= image_refs_value(child);
            }
        }
        GoValue::Array(items) => {
            for item in items.iter_mut() {
                changed |= image_refs_value(item);
            }
        }
        _ => {}
    }
    changed
}

/// `normalizeXAIImageRef`.
fn image_ref(value: &mut GoValue) -> bool {
    let GoValue::Object(r) = value else {
        return false;
    };
    let original_url = match r.get("url") {
        Some(GoValue::String(s)) => s.clone(),
        _ => String::new(),
    };
    let mut url = original_url.trim().to_owned();
    let has_image_url = r.contains_key("image_url");
    if url.is_empty() {
        url = match r.get("image_url") {
            Some(GoValue::String(s)) => s.trim().to_owned(),
            Some(GoValue::Object(m)) => match m.get("url") {
                Some(GoValue::String(s)) => s.trim().to_owned(),
                _ => String::new(),
            },
            _ => String::new(),
        };
    }
    if url.is_empty() || (url == original_url && !has_image_url) {
        return false;
    }
    r.insert("url".into(), GoValue::String(url));
    r.remove("image_url");
    true
}

#[cfg(test)]
#[test]
fn image_normalization_keeps_text_and_finds_escaped_keys() {
    let text = br#"{ "input": [{"text": "hello"}] }"#;
    assert_eq!(normalize_image_refs(text.to_vec()), text);
    let escaped = br#"{"input":[{"\u0069mage":{"image_url":" https://example.test/a "}}]}"#;
    let normalized = normalize_image_refs(escaped.to_vec());
    assert_eq!(normalized, br#"{"input":[{"image":{"url":"https://example.test/a"}}]}"#);
}
