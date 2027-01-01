//! xAI namespace restoration, encrypted-content sanitizing and status errors. Native
//! reasoning and server-tool traces retain their wire identities.

use std::collections::HashMap;
use std::time::Duration;

use crate::exec::{ExecError, FailureScope};
use crate::gostr::GoStr;
use crate::json::{self as gj, Kind, Res};
use crate::kimi_edit;
use crate::reported_error::ReportedError;

pub(crate) const FUNCTION: &str = "function";
pub(crate) const CUSTOM: &str = "custom";
pub(crate) const NAMESPACE: &str = "namespace";
pub(crate) const WEB_SEARCH: &str = "web_search";

/// `xaiNamespaceToolRef`: what a flattened or folded tool name stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NamespaceRef {
    pub namespace: String,
    pub name: String,
    pub dispatcher: bool,
}

pub(crate) type NamespaceRefs = HashMap<String, NamespaceRef>;

/// gjson `Result.String()` trimmed like Go's `strings.TrimSpace`.
pub(crate) fn text(r: &Res<'_>) -> String {
    r.str().trim().to_owned()
}

/// `json.Marshal([]json.RawMessage)`: each item compacted with HTML escaping.
pub(crate) fn marshal_raw(items: &[Vec<u8>]) -> Vec<u8> {
    let compacted: Vec<Vec<u8>> = items.iter().map(|i| gj::compact(i, true)).collect();
    gj::join(&compacted)
}

/// Rewrites elements of the array at `path` on their own bytes and puts them all back in one
/// pass; an element `edit` answers `None` for and the bytes between the elements stay. An
/// edit by path on the whole body instead reads it from the start once per element.
pub(crate) fn edit_elements(body: &mut Vec<u8>, path: &str, mut edit: impl FnMut(&Res<'_>) -> Option<Vec<u8>>) {
    let array = gj::get(body, path);
    if !array.is_array() {
        return;
    }
    let edits = array
        .array()
        .iter()
        .filter_map(|item| edit(item).map(|raw| (kimi_edit::span(item), raw)))
        .collect();
    drop(array);
    kimi_edit::splice(body, edits);
}

pub(crate) fn request_has_native_x_search(body: &[u8]) -> bool {
    // `tools.#(type=="x_search")`, then any `additional_tools` input item declaring it.
    let has =
        |tools: &Res<'_>| tools.is_array() && tools.array().iter().any(|t| &*t.get("type").bytes() == b"x_search");
    if has(&gj::get(body, "tools")) {
        return true;
    }
    let input = gj::get(body, "input");
    input.is_array()
        && input
            .array()
            .iter()
            .any(|item| &*item.get("type").bytes() == b"additional_tools" && has(&item.get("tools")))
}

/// `qualifyXAINamespaceToolName`.
pub(crate) fn qualify(namespace: &str, tool: &str) -> String {
    let (namespace, tool) = (namespace.trim(), tool.trim());
    if namespace.is_empty() || tool.is_empty() || tool.starts_with("mcp__") {
        return tool.to_owned();
    }
    let prefix = if namespace.ends_with("__") {
        namespace.to_owned()
    } else {
        format!("{namespace}__")
    };
    if tool.starts_with(&prefix) {
        tool.to_owned()
    } else {
        format!("{prefix}{tool}")
    }
}

/// `xaiNamespaceRestorer`: flattened (`ns__tool`) or folded (dispatcher) calls back to
/// the client's namespaced shape.
pub(crate) struct NamespaceRestorer {
    refs: NamespaceRefs,
    dispatcher_items: HashMap<String, String>,
}

impl NamespaceRestorer {
    pub(crate) fn new(refs: NamespaceRefs) -> Self {
        Self {
            refs,
            dispatcher_items: HashMap::new(),
        }
    }

    pub(crate) fn restore(&mut self, mut data: Vec<u8>) -> Vec<u8> {
        if self.refs.is_empty() || data.is_empty() || !gj::valid(&data) {
            return data;
        }
        match &*gj::get(&data, "type").bytes() {
            b"response.output_item.added" => {
                let item = gj::get(&data, "item");
                if &*item.get("type").bytes() == b"function_call" {
                    let name = text(&item.get("name"));
                    let id = text(&item.get("id"));
                    if let Some(r) = self.refs.get(&name).filter(|r| r.dispatcher) {
                        if !id.is_empty() {
                            self.dispatcher_items.insert(id, r.namespace.clone());
                        }
                        let namespace = r.namespace.clone();
                        gj::set_str(&mut data, "item.namespace", namespace);
                    }
                }
                data
            }
            b"response.function_call_arguments.done" => {
                let id = text(&gj::get(&data, "item_id"));
                if let Some(namespace) = self.dispatcher_items.get(&id) {
                    let raw = gj::get(&data, "arguments").str().into_owned();
                    if let Some((_, child)) = unwrap_dispatcher_arguments(&raw, namespace, &self.refs) {
                        gj::set_str(&mut data, "arguments", child);
                    }
                }
                data
            }
            _ => {
                data = restore_at_path(data, "item", &self.refs);
                let output = gj::get(&data, "response.output");
                if output.is_array() {
                    let count = output.array().len();
                    for index in 0..count {
                        data = restore_at_path(data, &format!("response.output.{index}"), &self.refs);
                    }
                }
                data
            }
        }
    }
}

/// `restoreAtPath`.
fn restore_at_path(mut data: Vec<u8>, path: &str, refs: &NamespaceRefs) -> Vec<u8> {
    if &*gj::get(&data, &format!("{path}.type")).bytes() != b"function_call" {
        return data;
    }
    let qualified = text(&gj::get(&data, &format!("{path}.name")));
    let Some(r) = refs.get(&qualified) else {
        return data;
    };
    if r.dispatcher {
        let raw = gj::get(&data, &format!("{path}.arguments")).str().into_owned();
        let (child_name, child_args) = match unwrap_dispatcher_arguments(&raw, &r.namespace, refs) {
            Some((name, args)) => (name, args),
            None => (r.name.clone(), Vec::new()),
        };
        if !gj::set_str(&mut data, &format!("{path}.namespace"), &r.namespace) {
            return data;
        }
        if !child_name.is_empty() {
            gj::set_str(&mut data, &format!("{path}.name"), child_name);
        }
        if !child_args.is_empty() {
            gj::set_str(&mut data, &format!("{path}.arguments"), child_args);
        }
        return data;
    }
    let original = data.clone();
    if !gj::set_str(&mut data, &format!("{path}.name"), &r.name)
        || !gj::set_str(&mut data, &format!("{path}.namespace"), &r.namespace)
    {
        return original;
    }
    data
}

/// `unwrapXAIDispatcherArguments`: the child tool name and arguments of a folded call.
pub(crate) fn unwrap_dispatcher_arguments(
    raw: &str,
    namespace: &str,
    refs: &NamespaceRefs,
) -> Option<(String, Vec<u8>)> {
    let raw = raw.as_bytes();
    if !gj::valid(raw) {
        return None;
    }
    let parsed = gj::parse(raw);
    let name = parsed.get("name");
    if name.kind != Kind::String {
        return None;
    }
    let child = text(&name);
    if child.is_empty() {
        return None;
    }
    if !namespace.is_empty() {
        if refs.get(&qualify(namespace, &child)).is_some_and(|r| r.dispatcher) {
            return None;
        }
    } else {
        let is_child = refs
            .values()
            .any(|r| r.dispatcher && (r.name == child || r.namespace == child));
        if !is_child && !parsed.get("arguments").exists() {
            return None;
        }
    }
    let arguments = parsed.get("arguments");
    let mut args = if arguments.exists() {
        if arguments.kind == Kind::String {
            arguments.bytes().into_owned()
        } else {
            arguments.raw().to_vec()
        }
    } else {
        match gj::try_delete(raw, "name") {
            Ok(cleaned) if !cleaned.is_empty() && cleaned != b"{}" => cleaned,
            _ => b"{}".to_vec(),
        }
    };
    if args.is_empty() {
        args = b"{}".to_vec();
    }
    Some((child, args))
}

/// `restoreXAIClientWebSearchName`: the client's `web_search` function back from its alias.
pub(crate) fn restore_web_search_name(mut data: Vec<u8>, alias: &str) -> Vec<u8> {
    if alias.is_empty() || !data.windows(alias.len()).any(|w| w == alias.as_bytes()) || !gj::valid(&data) {
        return data;
    }
    if text(&gj::get(&data, "item.namespace")).is_empty() {
        for path in ["item.name", "item.function.name"] {
            if text(&gj::get(&data, path)) == alias {
                gj::set_str(&mut data, path, WEB_SEARCH);
            }
        }
    }
    for base in ["response.output", "output"] {
        let output = gj::get(&data, base);
        if !output.is_array() {
            continue;
        }
        let items: Vec<(bool, String, String)> = output
            .array()
            .iter()
            .map(|item| {
                (
                    !text(&item.get("namespace")).is_empty(),
                    text(&item.get("name")),
                    text(&item.get("function.name")),
                )
            })
            .collect();
        for (index, (namespaced, name, function_name)) in items.into_iter().enumerate() {
            if namespaced {
                continue;
            }
            if name == alias {
                gj::set_str(&mut data, &format!("{base}.{index}.name"), WEB_SEARCH);
            }
            if function_name == alias {
                gj::set_str(&mut data, &format!("{base}.{index}.function.name"), WEB_SEARCH);
            }
        }
    }
    if text(&gj::get(&data, "namespace")).is_empty() && text(&gj::get(&data, "name")) == alias {
        gj::set_str(&mut data, "name", WEB_SEARCH);
    }
    data
}

/// `sanitizeXAIInputEncryptedContent`: reasoning blobs that are not Grok encrypted
/// content lose `encrypted_content`; such compaction items are dropped.
pub(crate) fn sanitize_input_encrypted_content(body: Vec<u8>) -> Vec<u8> {
    let input = gj::get(&body, "input");
    if !input.is_array() {
        return body;
    }
    let mut items = Vec::new();
    let mut changed = false;
    for item in input.array() {
        let item_type = text(&item.get("type"));
        if item_type != "reasoning" && item_type != "compaction" {
            items.push(item.raw().to_vec());
            continue;
        }
        let encrypted = item.get("encrypted_content");
        if !encrypted.exists() {
            items.push(item.raw().to_vec());
            continue;
        }
        let invalid = match encrypted.kind {
            Kind::String => crate::signature::inspect_grok_encrypted_content(&*encrypted.bytes()).is_err(),
            _ => true,
        };
        if !invalid {
            items.push(item.raw().to_vec());
            continue;
        }
        if item_type == "compaction" {
            changed = true;
            continue;
        }
        match gj::try_delete(item.raw(), "encrypted_content") {
            Ok(next) => {
                items.push(next);
                changed = true;
            }
            Err(_) => items.push(item.raw().to_vec()),
        }
    }
    if !changed {
        return body;
    }
    let raw = marshal_raw(&items);
    let Ok(updated) = gj::try_set_raw(&body, "input", raw) else {
        return body;
    };
    merge_adjacent_reasoning_summaries(updated)
}

/// `normalizeXAIInputReasoningItems`: null `content` and `encrypted_content` removed from
/// reasoning input items, then adjacent summaries merged.
pub(crate) fn normalize_input_reasoning_items(mut body: Vec<u8>) -> Vec<u8> {
    edit_elements(&mut body, "input", |item| {
        if &*item.get("type").bytes() != b"reasoning" {
            return None;
        }
        let mut updated = item.raw().to_vec();
        for field in ["content", "encrypted_content"] {
            let value = gj::get(&updated, field);
            if value.exists() && value.kind == Kind::Null {
                updated = gj::try_delete(&updated, field).ok()?;
            }
        }
        (updated != item.raw()).then_some(updated)
    });
    merge_adjacent_reasoning_summaries(body)
}

/// `mergeAdjacentXAIInputReasoningSummaries`: reasoning items carrying only a summary join
/// the summary of the reasoning item before them.
fn merge_adjacent_reasoning_summaries(body: Vec<u8>) -> Vec<u8> {
    let input = gj::get(&body, "input");
    if !input.is_array() {
        return body;
    }
    let mut changed = false;
    let mut items: Vec<Vec<u8>> = Vec::new();
    let mut rest = input.array().into_iter().peekable();
    while let Some(first) = rest.next() {
        let mut added = Vec::new();
        if &*first.get("type").bytes() == b"reasoning" && first.get("summary").is_array() {
            while let Some(next) = rest.next_if(is_summary_only) {
                added.extend(next.get("summary").array());
            }
        }
        if added.is_empty() {
            items.push(first.raw().to_vec());
        } else {
            items.push(append_summary(&first, &added));
            changed = true;
        }
    }
    if !changed {
        return body;
    }
    gj::try_set_raw(&body, "input", marshal_raw(&items)).unwrap_or(body)
}

fn is_summary_only(item: &Res<'_>) -> bool {
    let summary = item.get("summary");
    &*item.get("type").bytes() == b"reasoning"
        && summary.is_array()
        && !summary.array().is_empty()
        && item
            .map()
            .iter()
            .all(|(name, _)| name.as_slice() == b"type" || name.as_slice() == b"summary")
}

/// `item` with `added` behind the entries of its summary, written once.
fn append_summary(item: &Res<'_>, added: &[Res<'_>]) -> Vec<u8> {
    let existing = item.get("summary").array();
    let all: Vec<&[u8]> = existing.iter().chain(added).map(|entry| entry.raw()).collect();
    let mut updated = item.raw().to_vec();
    gj::set_raw(&mut updated, "summary", gj::join(&all));
    updated
}

/// `xaiFreeUsageExhaustedCooldown`.
const FREE_USAGE_COOLDOWN: Duration = Duration::from_secs(24 * 3600);

/// `xaiStatusErr`: a 403 for an invalidated access token becomes 401 (so the refresh and
/// retry runs) and free-tier exhaustion carries a 24-hour retry hint.
pub(crate) fn status_error(status: u16, body: &[u8]) -> ExecError {
    let message = String::from_utf8_lossy(body).into_owned();
    let mut error = crate::openai_compat::status_err(status, message).from_upstream();
    apply_status_error(&mut error, body);
    error
}

/// Apply the provider's status policy without replacing the error's original body.
pub(crate) fn apply_status_error(error: &mut ExecError, body: &[u8]) {
    if normalize_refusal(error, body) {
        return;
    }
    if error.status == 403 && is_bad_credentials(body) {
        error.status = 401;
    }
    if error.status != 429 || body.is_empty() {
        return;
    }
    let code = gj::get(body, "code").str().go_lower();
    let mut msg = gj::get(body, "error").str().go_lower();
    if msg.is_empty() {
        msg = String::from_utf8_lossy(body).go_lower();
    }
    if code.contains("free-usage-exhausted")
        || msg.contains("free-usage-exhausted")
        || msg.contains("included free usage")
    {
        error.retry_after = Some(FREE_USAGE_COOLDOWN);
    }
}

/// Keep the received body for classification and capture. The client detail is separate.
pub(crate) fn normalize_refusal(error: &mut ExecError, body: &[u8]) -> bool {
    const CONTEXT_MARKER: &str = "[input_too_large]";
    const SPENDING_LIMIT: &str = "personal-team-blocked:spending-limit";
    match error.status {
        400 => {
            let message = ["error", "error.message", "message", "body.error", "body.error.message"]
                .into_iter()
                .map(|path| gj::get(body, path))
                .filter(|field| field.kind == Kind::String)
                .map(|field| field.str())
                .find(|text| text.contains(CONTEXT_MARKER));
            let Some(text) = message else { return false };
            let message = token_counts(&text).map_or_else(
                || text.into_owned(),
                |(used, limit)| format!("prompt is too long: {used} tokens > {limit} maximum"),
            );
            let detail = serde_json::json!({"error": {
                "type": "invalid_request_error", "code": "context_length_exceeded", "message": message,
            }});
            error.scope = FailureScope::Request;
            error.reported_error = ReportedError::openai(&detail.to_string(), error.status);
        }
        402 | 403
            if ["code", "error.code", "body.code", "body.error.code"]
                .iter()
                .any(|path| gj::get(body, path).str() == SPENDING_LIMIT) =>
        {
            error.scope = FailureScope::CredentialQuotaExhausted;
            error.retry_after = error
                .retry_after
                .max(crate::upstream::rate_limit_delay(429, &error.headers))
                .max(Some(Duration::from_secs(1800)));
        }
        _ => return false,
    }
    true
}

fn token_counts(message: &str) -> Option<(u64, u64)> {
    let counts = message.rsplit_once('(')?.1.split_once(')')?.0;
    let (used, limit) = counts.split_once('>')?;
    let tokens = |count: &str| count.trim().strip_suffix(" tokens")?.parse().ok();
    Some((tokens(used)?, tokens(limit)?))
}

/// `isXAIBadCredentialsBody`.
pub(crate) fn is_bad_credentials(body: &[u8]) -> bool {
    if ["code", "error.code", "body.error.code"]
        .iter()
        .any(|p| gj::get(body, p).str().go_lower().contains("bad-credentials"))
    {
        return true;
    }
    if ["error", "error.message", "message", "body.error", "body.error.message"]
        .iter()
        .any(|p| {
            gj::get(body, p)
                .str()
                .go_lower()
                .contains("access token could not be validated")
        })
    {
        return true;
    }
    let raw = String::from_utf8_lossy(body).go_lower();
    raw.contains("bad-credentials") || raw.contains("access token could not be validated")
}

#[cfg(test)]
#[path = "xai_response_tests.rs"]
mod tests;
