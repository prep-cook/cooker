//! Edits and checks on the request body.

use super::*;

/// The executor keeps bodies as text; shared byte APIs never split UTF-8 they were given.
/// `String::from_utf8_lossy` with the fast validator first: request bodies are
/// almost always valid UTF-8, and the lossy decoder's own check is several times slower.
pub(super) fn utf8(bytes: &[u8]) -> std::borrow::Cow<'_, str> {
    std::str::from_utf8(bytes).map_or_else(|_| String::from_utf8_lossy(bytes), std::borrow::Cow::Borrowed)
}

pub(super) fn text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// `helps.SetStringIfDifferent`.
pub(super) fn set_string_if_different(body: String, path: &str, value: &str) -> String {
    let current = rawjson::get(&body, path);
    if current.kind() == gjson::Kind::String && current.str() == value {
        return body;
    }
    rawjson::set_str(&body, path, value)
}

/// Preserve the untouched slices of the caller's arrays, including string escapes.
/// An empty replacement removes an item and one adjacent separator.
fn edit_array(array: &rawjson::Value, edit: impl Fn(&rawjson::Value) -> Option<String>) -> Option<String> {
    let raw = array.json();
    let mut out = String::new();
    let mut at = 0;
    let mut kept = false;
    let mut previous = 0;
    for item in array.items() {
        let start = rawjson::offset(raw, &item)?;
        let end = start + item.json().len();
        if let Some(replacement) = edit(&item) {
            if replacement.is_empty() {
                if kept {
                    out.push_str(&raw[at..previous]);
                    at = end;
                } else {
                    out.push_str(&raw[at..start]);
                    at = end;
                    let tail = raw[end..].trim_start();
                    if let Some(rest) = tail.strip_prefix(',') {
                        at = raw.len() - rest.len();
                    }
                }
            } else {
                out.push_str(&raw[at..start]);
                out.push_str(&replacement);
                at = end;
                kept = true;
            }
        } else {
            kept = true;
        }
        previous = end;
    }
    if at == 0 {
        return None;
    }
    out.push_str(&raw[at..]);
    Some(out)
}

pub(super) fn prepare_content(mut body: String, first_party: bool, caller: &[u8], default_hour: bool) -> String {
    if first_party && body.contains(r#""""#) {
        let messages = rawjson::get(&body, "messages");
        if let Some(edited) = edit_array(&messages, |message| {
            let content = message.get("content");
            let parts = edit_array(&content, |part| {
                (part.get("type").str() == "text" && part.get("text").json() == r#""""#).then(String::new)
            })?;
            if message.get("role").str() == "assistant" && parts[1..parts.len() - 1].trim().is_empty() {
                return Some(String::new());
            }
            Some(rawjson::set_raw(message.json(), "content", &parts))
        }) {
            body = rawjson::set_raw(&body, "messages", &edited);
        }
    }
    let tools = rawjson::get(&body, "tools");
    if let Some(edited) = edit_array(&tools, |tool| {
        let model = tool.get("model");
        if model.kind() != gjson::Kind::String || !tool.get("type").str().trim().go_lower().starts_with("advisor_") {
            return None;
        }
        let (base, suffix) = crate::thinking::split_suffix(model.str().trim());
        (suffix.is_some() && !base.trim().is_empty()).then(|| rawjson::set_str(tool.json(), "model", base.trim()))
    }) {
        body = rawjson::set_raw(&body, "tools", &edited);
    }
    cloak::apply_ttls(body, &utf8(caller), default_hour)
}

/// Only the upstream can issue the encrypted references it requires on replay.
/// Keep the tool call paired with its result even if none of the entries survive.
pub(super) fn sanitize_search_history(body: String) -> String {
    if !body.contains("web_search_") && !body.contains(r"\u") {
        return body;
    }
    let messages = rawjson::get(&body, "messages");
    let edited = edit_array(&messages, |message| {
        if message.get("role").str() != "assistant" {
            return None;
        }
        let parts = edit_array(&message.get("content"), sanitize_search_block)?;
        Some(rawjson::set_raw(message.json(), "content", &parts))
    });
    match edited {
        Some(edited) => rawjson::set_raw(&body, "messages", &edited),
        None => body,
    }
}

fn sanitize_search_block(block: &rawjson::Value) -> Option<String> {
    let mut edited = None;
    if block.get("type").str() == "web_search_tool_result"
        && let Some(entries) = edit_array(&block.get("content"), |entry| {
            matches!(entry.get("encrypted_content").json(), "" | r#""""#).then(String::new)
        })
    {
        edited = Some(rawjson::set_raw(block.json(), "content", &entries));
    }
    if let Some(citations) = edit_array(&block.get("citations"), |citation| {
        (citation.get("type").str() == "web_search_result_location"
            && matches!(citation.get("encrypted_index").json(), "" | r#""""#))
        .then(String::new)
    }) {
        let raw = edited.as_deref().unwrap_or(block.json());
        edited = Some(if citations[1..citations.len() - 1].trim().is_empty() {
            rawjson::delete(raw, "citations")
        } else {
            rawjson::set_raw(raw, "citations", &citations)
        });
    }
    edited
}

/// `sanitizeClaudeMessagesForClaudeUpstreamWithDebug`: Claude-family targets (and
/// compat models, which keep empty thinking blocks) go through the shared Messages
/// signature sanitizer; then empty web_search domain lists are removed.
pub(super) fn sanitize_for_upstream(mut body: String, base_model: &str, preserve_empty_thinking: bool) -> String {
    use crate::signature::{Provider, provider_from_model_name, sanitize_claude_messages_for_claude_upstream};
    if (provider_from_model_name(base_model) == Provider::Claude || preserve_empty_thinking)
        && let Some(sanitized) = sanitize_claude_messages_for_claude_upstream(body.as_bytes(), preserve_empty_thinking)
    {
        body = text(sanitized);
    }
    // sanitizeClaudeWebSearchDomains: one rewrite of `tools`, however many lists are empty.
    let tools = rawjson::get(&body, "tools");
    if let Some(edited) = edit_array(&tools, drop_empty_domains) {
        body = rawjson::set_raw(&body, "tools", &edited);
    }
    body
}

/// A web_search tool without its empty domain lists, when it has any.
fn drop_empty_domains(tool: &rawjson::Value) -> Option<String> {
    if !tool.get("type").str().starts_with("web_search_") {
        return None;
    }
    let mut edited = None;
    for field in ["allowed_domains", "blocked_domains"] {
        let list = tool.get(field);
        if list.kind() == gjson::Kind::Array && list.array().is_empty() {
            edited = Some(rawjson::delete(edited.as_deref().unwrap_or(tool.json()), field));
        }
    }
    edited
}

/// Anthropic takes a binding policy only beside an explicit adaptive mode.
pub(super) fn adaptive(body: &str) -> bool {
    rawjson::string(body, "thinking.type")
        .trim()
        .eq_ignore_ascii_case("adaptive")
}

/// Thinking is sent back and nobody chose what happens when its conversation changed.
pub(super) fn unbound_thinking(body: &str) -> bool {
    !rawjson::get(body, "thinking.block_binding").exists()
        && rawjson::get(body, "messages").items().iter().any(|message| {
            message
                .get("content")
                .items()
                .iter()
                .any(|part| matches!(part.get("type").str(), "thinking" | "redacted_thinking"))
        })
}

pub(super) fn with_prefix_drop(body: &str) -> String {
    rawjson::set_str(body, "thinking.block_binding.prefix_mismatch_behavior", "drop_block")
}

/// A shaped request may retry only when the proxy supplied the binding policy.
pub(super) fn enable_prefix_drop(body: String, base_model: &str) -> (String, bool) {
    if betas::progress_display(base_model) && adaptive(&body) && unbound_thinking(&body) {
        return (with_prefix_drop(&body), true);
    }
    (body, false)
}

/// Matches the generic gateway error observed for rejected history, or Anthropic's
/// explicit signature validation error, without retrying ordinary invalid requests.
pub(super) fn history_rejection(error: &ExecError) -> bool {
    if error.status != 400 {
        return false;
    }
    let body = String::from_utf8_lossy(&error.body);
    body.contains("upstream_error") || body.go_lower().contains("signature")
}

/// Removes thinking only from completed assistant turns after the upstream rejected
/// preserved history. The trailing assistant tool_use -> user tool_result cycle stays
/// intact. Returns `None` if no block was removed.
pub(super) fn drop_completed_thinking(body: &[u8], cch: bool) -> Option<Vec<u8>> {
    use crate::json;
    use std::borrow::Cow;

    let messages = json::get(body, "messages");
    if !messages.is_array() {
        return None;
    }
    let messages = messages.array();
    let active = messages
        .iter()
        .rposition(|message| {
            &*message.get("role").bytes() == b"assistant"
                && message
                    .get("content")
                    .array()
                    .iter()
                    .any(|part| &*part.get("type").bytes() == b"tool_use")
        })
        .filter(|index| {
            messages[*index + 1..].iter().all(|message| {
                let content = message.get("content");
                let role = message.get("role").bytes();
                &*role == b"system"
                    || (&*role == b"user"
                        && content.is_array()
                        && !content.array().is_empty()
                        && content
                            .array()
                            .iter()
                            .any(|part| &*part.get("type").bytes() == b"tool_result"))
            })
        });
    let mut kept_messages: Vec<Cow<'_, [u8]>> = Vec::with_capacity(messages.len());
    let mut modified = false;
    for (index, message) in messages.iter().enumerate() {
        if Some(index) == active || &*message.get("role").bytes() != b"assistant" {
            kept_messages.push(message.raw.clone());
            continue;
        }
        let content = message.get("content");
        if !content.is_array() {
            kept_messages.push(message.raw.clone());
            continue;
        }
        let mut kept_parts = Vec::with_capacity(content.array().len());
        let mut message_modified = false;
        for part in content.array().iter() {
            let kind = part.get("type").bytes();
            if &*kind == b"thinking" || &*kind == b"redacted_thinking" {
                message_modified = true;
                modified = true;
            } else {
                kept_parts.push(part.raw.clone());
            }
        }
        if !message_modified {
            kept_messages.push(message.raw.clone());
        } else if !kept_parts.is_empty() {
            let updated = json::try_set_raw(message.raw(), "content", json::join(&kept_parts)).ok()?;
            kept_messages.push(Cow::Owned(updated));
        }
    }
    if !modified {
        return None;
    }
    let joined = json::join(&kept_messages);
    drop(kept_messages);
    let out = json::try_set_raw(body, "messages", joined).ok()?;
    let out = String::from_utf8(out).ok()?;
    let out = rawjson::delete(&out, "thinking.block_binding");
    if cch {
        return Some(signing::sign(out).ok()?.into_bytes());
    }
    Some(out.into_bytes())
}

/// `extractAndRemoveBetas`.
pub(super) fn extract_betas(body: String, preserve_body: bool) -> (Vec<String>, String) {
    let v = rawjson::get(&body, "betas");
    if !v.exists() {
        return (Vec::new(), body);
    }
    let betas = if v.kind() == gjson::Kind::Array {
        v.array()
            .iter()
            .map(|b| b.str().trim().to_owned())
            .filter(|b| !b.is_empty())
            .collect()
    } else {
        Some(v.str().trim().to_owned())
            .filter(|b| !b.is_empty())
            .into_iter()
            .collect()
    };
    let body = if preserve_body {
        body
    } else {
        rawjson::delete(&body, "betas")
    };
    (betas, body)
}

/// Sets `limit` as `max_tokens` on a body without one; `limit` is resolved only then. Without
/// a positive limit the body goes as the client sent it, and Anthropic answers a missing limit
/// itself.
pub(super) fn default_max_tokens(body: String, limit: impl FnOnce() -> Option<u64>) -> String {
    if !rawjson::valid(&body) || rawjson::get(&body, "max_tokens").exists() {
        return body;
    }
    match limit().filter(|n| *n > 0) {
        Some(max) => rawjson::set_raw(&body, "max_tokens", &max.to_string()),
        None => body,
    }
}

/// Fill `thinking.display: updates` for progress-display models with active thinking.
pub(super) fn cloak_thinking_display(body: String) -> String {
    if rawjson::get(&body, "thinking.display").exists() || !betas::progress_display(&rawjson::string(&body, "model")) {
        return body;
    }
    match rawjson::string(&body, "thinking.type").trim().go_lower().as_str() {
        "adaptive" | "enabled" => rawjson::set_str(&body, "thinking.display", "updates"),
        _ => body,
    }
}

/// `injectFakeUserID`: a caller's valid Claude Code user ID is kept.
/// `injectFakeUserID`: a missing or invalid `metadata.user_id` is replaced.
pub(super) fn needs_fake_user_id(body: &str) -> bool {
    let existing = rawjson::string(body, "metadata.user_id");
    !rawjson::get(body, "metadata").exists() || existing.is_empty() || !detect::valid_user_id(&existing)
}

/// `injectClaudeDiagnosticsWithState`: after context_management when present.
pub(super) fn inject_diagnostics(body: &str, previous_message_id: &str) -> String {
    let value = if previous_message_id.is_empty() {
        r#"{"previous_message_id":null}"#.to_owned()
    } else {
        format!(
            r#"{{"previous_message_id":{}}}"#,
            rawjson::js_string(previous_message_id)
        )
    };
    if rawjson::get(body, "diagnostics").exists() {
        return rawjson::set_raw(body, "diagnostics", &value);
    }
    let cm = rawjson::get(body, "context_management");
    if let Some(start) = rawjson::offset(body, &cm) {
        let end = start + cm.json().len();
        return format!("{},\"diagnostics\":{value}{}", &body[..end], &body[end..]);
    }
    rawjson::set_raw(body, "diagnostics", &value)
}

/// `disableThinkingIfToolChoiceForced`.
pub(super) fn disable_thinking_if_tool_choice_forced(body: String) -> String {
    if !matches!(rawjson::get(&body, "tool_choice.type").str(), "any" | "tool") {
        return body;
    }
    let mut body = rawjson::delete(&body, "thinking");
    body = rawjson::delete(&body, "output_config.effort");
    let oc = rawjson::get(&body, "output_config");
    let mut members = 0;
    oc.each(|_, _| {
        members += 1;
        true
    });
    if oc.kind() == gjson::Kind::Object && members == 0 {
        body = rawjson::delete(&body, "output_config");
    }
    body
}

/// `normalizeClaudeSamplingForUpstream`.
pub(super) fn normalize_sampling(mut body: String, native: bool) -> String {
    let thinking = matches!(
        rawjson::string(&body, "thinking.type").trim().go_lower().as_str(),
        "enabled" | "adaptive" | "auto"
    );
    if !native {
        body = rawjson::delete_owned(body, "temperature");
        body = rawjson::delete_owned(body, "top_p");
        if thinking {
            body = rawjson::delete_owned(body, "top_k");
        }
        return body;
    }
    if thinking {
        let t = rawjson::get(&body, "temperature");
        if t.exists() && t.f64() != 1.0 {
            body = rawjson::delete(&body, "temperature");
        }
        let p = rawjson::get(&body, "top_p");
        if p.exists() && p.f64() < 0.95 {
            body = rawjson::delete(&body, "top_p");
        }
        return rawjson::delete_owned(body, "top_k");
    }
    if rawjson::get(&body, "temperature").exists() && rawjson::get(&body, "top_p").exists() {
        body = rawjson::delete(&body, "top_p");
    }
    body
}

fn has_mid_system(body: &str) -> bool {
    rawjson::get(body, "messages")
        .items()
        .iter()
        .any(|m| m.get("role").str().trim().go_eq_fold("system"))
}

/// `validateClaudeMidSystemMessageModel`.
pub(super) fn validate_mid_system(body: &str, confirmed: bool, first_party: bool) -> Result<(), ExecError> {
    if confirmed || !first_party || !cloak::legacy_system_reminder(body) || !has_mid_system(body) {
        return Ok(());
    }
    let model = rawjson::string(body, "model");
    let model = if model.is_empty() { "unknown".to_owned() } else { model };
    Err(ExecError::local(
        400,
        FailureScope::Request,
        format!(
            "invalid_request_error: role 'system' is not supported on this model. Model {model:?} predates mid-conversation system turns, so system instructions must stay in the top-level system field for it."
        ),
    ))
}

/// `rebuildMidSystemMessagesToTopLevel`: fold role=system turns into `system`.
pub(super) fn rebuild_mid_system(body: &str) -> String {
    let messages = rawjson::get(body, "messages");
    if messages.kind() != gjson::Kind::Array {
        return body.to_owned();
    }
    let mut moved = Vec::new();
    let mut kept = Vec::new();
    for m in messages.array() {
        if m.get("role").str().trim().go_eq_fold("system") {
            moved.extend(system_text_parts(&m.get("content")));
        } else {
            kept.push(m.json().to_owned());
        }
    }
    if moved.is_empty() {
        return body.to_owned();
    }
    let mut parts = system_text_parts(&rawjson::get(body, "system"));
    parts.extend(moved);
    let body = rawjson::set_raw(body, "system", &format!("[{}]", parts.join(",")));
    rawjson::set_raw(&body, "messages", &format!("[{}]", kept.join(",")))
}

/// `claudeSystemTextParts`: strings become text blocks, text objects stay raw.
fn system_text_parts(content: &rawjson::Value<'_>) -> Vec<String> {
    let block = |text: &str| rawjson::set_str(r#"{"type":"text","text":""}"#, "text", text);
    match content.kind() {
        gjson::Kind::String if !content.str().trim().is_empty() => vec![block(content.str())],
        gjson::Kind::Array => content
            .array()
            .iter()
            .filter_map(|item| match item.kind() {
                gjson::Kind::String if !item.str().trim().is_empty() => Some(block(item.str())),
                gjson::Kind::Object
                    if item.get("type").str() == "text" && !item.get("text").str().trim().is_empty() =>
                {
                    Some(item.json().to_owned())
                }
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// `util.StripClaudeCodeAttributionSystem`.
pub(super) fn strip_attribution_system(body: &str) -> String {
    let system = rawjson::get(body, "system");
    let attribution = |t: &str| t.trim_start().starts_with(cloak::BILLING_PREFIX);
    match system.kind() {
        gjson::Kind::String if attribution(system.str()) => rawjson::delete(body, "system"),
        gjson::Kind::Array => {
            let blocks = system.array();
            let kept: Vec<String> = blocks
                .iter()
                .filter(|b| !(b.get("type").str() == "text" && attribution(b.get("text").str())))
                .map(|b| b.json().to_owned())
                .collect();
            if kept.len() == blocks.len() {
                body.to_owned()
            } else if kept.is_empty() {
                rawjson::delete(body, "system")
            } else {
                rawjson::set_raw(body, "system", &format!("[{}]", kept.join(",")))
            }
        }
        _ => body.to_owned(),
    }
}
