//! Repairing function calls, responses and signatures in the history.

use super::*;
use bytes::Bytes;
use std::collections::VecDeque;

/// One call or response of a turn: its ID and name.
struct FunctionRef {
    id: Vec<u8>,
    name: Vec<u8>,
}

/// `normalizeAntigravityGeminiFunctionResponseRoles`: missing response names are
/// repaired; a response-only turn after a call turn lists responses in call order
/// (matching on ID, else on name; others after them), then other parts, and becomes
/// a `model` turn.
pub(crate) fn normalize_function_response_roles(body: Vec<u8>) -> Vec<u8> {
    let body = repair_function_response_names(body);
    let contents = gj::get(&body, "request.contents");
    if !contents.is_array() {
        return body;
    }
    let mut edits: Vec<Replace> = Vec::new();
    let mut pending: Vec<FunctionRef> = Vec::new();
    for (index, content) in contents.array().iter().enumerate() {
        let parts = content.get("parts");
        if !parts.is_array() {
            pending.clear();
            continue;
        }
        let (mut calls, mut responses) = (Vec::new(), Vec::new());
        let (mut response_parts, mut other_parts): (Vec<Vec<u8>>, Vec<Vec<u8>>) = (Vec::new(), Vec::new());
        let items = parts.array();
        for part in &items {
            if part.get("functionCall").exists() {
                calls.push(FunctionRef {
                    id: part.get("functionCall.id").bytes().into_owned(),
                    name: part.get("functionCall.name").bytes().into_owned(),
                });
            } else if part.get("functionResponse").exists() {
                responses.push(FunctionRef {
                    id: part.get("functionResponse.id").bytes().into_owned(),
                    name: part.get("functionResponse.name").bytes().into_owned(),
                });
                response_parts.push(part.raw().to_vec());
            } else {
                other_parts.push(part.raw().to_vec());
            }
        }
        if items.is_empty() {
            pending.clear();
            continue;
        }
        if !calls.is_empty() && responses.is_empty() {
            pending = calls;
            continue;
        }
        if responses.is_empty() {
            if !other_parts.is_empty() {
                pending.clear();
            }
            continue;
        }
        if !calls.is_empty() {
            pending.clear();
            continue;
        }
        let mut replacement: Option<Vec<u8>> = None;
        if !pending.is_empty() {
            let mut ordered = in_call_order(&pending, &responses, &response_parts);
            ordered.extend(other_parts.iter().map(Vec::as_slice));
            // json.Marshal of []json.RawMessage: each part compacted, HTML escaped.
            let compacted: Vec<Vec<u8>> = ordered.iter().map(|p| gj::compact(p, true)).collect();
            let encoded = gj::join(&compacted);
            if encoded != parts.raw() {
                let mut item = content.raw().to_vec();
                if gj::set_raw(&mut item, "parts", &encoded) {
                    replacement = Some(item);
                }
            }
        }
        pending.clear();
        if other_parts.is_empty() && *content.get("role").bytes() != *b"model" {
            let mut item = replacement.unwrap_or_else(|| content.raw().to_vec());
            gj::set_str(&mut item, "role", "model");
            replacement = Some(item);
        }
        if let Some(item) = replacement {
            edits.push(Replace::new(&body, content, format!("request.contents.{index}"), item));
        }
    }
    drop(contents);
    replace_values(body, edits)
}

/// The response parts in the order of their calls, the rest after them. A call takes the
/// first free response with its ID, or with its name when it has no ID. Both are indexed,
/// so a turn costs its calls plus its responses.
fn in_call_order<'a>(calls: &[FunctionRef], responses: &[FunctionRef], parts: &'a [Vec<u8>]) -> Vec<&'a [u8]> {
    let mut by_id: HashMap<&[u8], VecDeque<usize>> = HashMap::new();
    let mut by_name: HashMap<&[u8], VecDeque<usize>> = HashMap::new();
    for (i, response) in responses.iter().enumerate() {
        by_id.entry(&response.id).or_default().push_back(i);
        by_name.entry(&response.name).or_default().push_back(i);
    }
    let mut used = vec![false; responses.len()];
    let mut ordered: Vec<&[u8]> = Vec::with_capacity(parts.len());
    for call in calls {
        let queue = if !call.id.is_empty() {
            by_id.get_mut(call.id.as_slice())
        } else if !call.name.is_empty() {
            by_name.get_mut(call.name.as_slice())
        } else {
            None
        };
        let Some(queue) = queue else { continue };
        // A response the other index gave away is skipped, once.
        while let Some(i) = queue.pop_front() {
            if !std::mem::replace(&mut used[i], true) {
                ordered.push(&parts[i]);
                break;
            }
        }
    }
    let unused = parts.iter().zip(&used).filter(|(_, used)| !**used);
    ordered.extend(unused.map(|(part, _)| part.as_slice()));
    ordered
}

/// A value to replace in a body: where the walk found it (when it borrows the body),
/// its path for `sjson.SetRawBytes` otherwise, and its new raw bytes.
pub(super) struct Replace {
    span: Option<(usize, usize)>,
    pub(super) path: String,
    pub(super) raw: Vec<u8>,
}

impl Replace {
    pub(super) fn new(body: &[u8], value: &Res<'_>, path: String, raw: Vec<u8>) -> Self {
        let found = value.raw();
        let span = (found.as_ptr() as usize)
            .checked_sub(body.as_ptr() as usize)
            .map(|start| (start, start + found.len()))
            .filter(|(start, end)| !found.is_empty() && *end <= body.len() && &body[*start..*end] == found);
        Self { span, path, raw }
    }
}

/// `sjson.SetRawBytes` of each replacement in order, in one pass over `body`: setting an
/// existing value replaces its bytes in place, so values found by one walk are spliced
/// instead of searched for again from the start for each edit. The values must not
/// nest. When one does not borrow the body, every edit goes through its path instead.
pub(super) fn replace_values(body: Vec<u8>, edits: Vec<Replace>) -> Vec<u8> {
    if edits.is_empty() {
        return body;
    }
    let mut spans: Vec<(usize, usize)> = Vec::with_capacity(edits.len());
    for edit in &edits {
        match edit.span {
            Some(span) if spans.last().is_none_or(|last| last.1 <= span.0) => spans.push(span),
            _ => {
                let mut body = body;
                for edit in edits {
                    #[cfg(test)]
                    SCHEMA_WORK.update(|(visits, splices, rescans)| (visits, splices, rescans + 1));
                    gj::set_raw(&mut body, &edit.path, edit.raw);
                }
                return body;
            }
        }
    }
    #[cfg(test)]
    SCHEMA_WORK.update(|(visits, splices, rescans)| (visits, splices + 1, rescans));
    let mut out = Vec::with_capacity(body.len() + edits.iter().map(|e| e.raw.len()).sum::<usize>());
    let mut at = 0;
    for (edit, (start, end)) in edits.iter().zip(spans) {
        out.extend_from_slice(&body[at..start]);
        out.extend_from_slice(&edit.raw);
        at = end;
    }
    out.extend_from_slice(&body[at..]);
    out
}

/// `repairAntigravityGeminiFunctionResponseNames`: a response with an ID and a missing
/// or `unknown` name takes the name of the call with that ID.
pub(super) fn repair_function_response_names(body: Vec<u8>) -> Vec<u8> {
    let contents = gj::get(&body, "request.contents");
    if !contents.is_array() {
        return body;
    }
    let contents = contents.array();
    let mut names: HashMap<Vec<u8>, Vec<u8>> = HashMap::new();
    for content in &contents {
        let parts = content.get("parts");
        if !parts.is_array() {
            continue;
        }
        for part in parts.array() {
            let call = part.get("functionCall");
            if !call.exists() {
                continue;
            }
            let id = trim_space(&call.get("id").bytes()).to_vec();
            let name = trim_space(&call.get("name").bytes()).to_vec();
            if !id.is_empty() && !name.is_empty() && name != b"unknown" {
                names.insert(id, name);
            }
        }
    }
    if names.is_empty() {
        return body;
    }
    let mut edits = Vec::new();
    for (i, content) in contents.iter().enumerate() {
        let parts = content.get("parts");
        if !parts.is_array() {
            continue;
        }
        for (j, part) in parts.array().iter().enumerate() {
            let response = part.get("functionResponse");
            if !response.exists() {
                continue;
            }
            let id = trim_space(&response.get("id").bytes()).to_vec();
            let name = trim_space(&response.get("name").bytes()).to_vec();
            if id.is_empty() || (!name.is_empty() && name != b"unknown") {
                continue;
            }
            let Some(real) = names.get(&id) else {
                continue;
            };
            let mut updated = part.raw().to_vec();
            if gj::set_str(&mut updated, "functionResponse.name", real) {
                edits.push(Replace::new(
                    &body,
                    part,
                    format!("request.contents.{i}.parts.{j}"),
                    updated,
                ));
            }
        }
    }
    drop(contents);
    replace_values(body, edits)
}

/// `util.IsGeminiClaudeToolUseID`: the reserved Claude-facing provenance namespace.
pub(crate) fn is_claude_provenance_id(id: &[u8]) -> bool {
    trim_space(id)
        .strip_prefix(b"cpa_gemini_")
        .is_some_and(|digest| digest.len() == 32 && digest.iter().all(u8::is_ascii_hexdigit))
}

/// `antigravityPayloadHasClaudeToolProvenanceID`.
fn has_provenance_id(body: &[u8]) -> bool {
    let contents = gj::get(body, "request.contents");
    if !contents.is_array() {
        return false;
    }
    let reserved = |part: &Res<'_>| {
        ["functionCall.id", "functionResponse.id"]
            .iter()
            .any(|path| is_claude_provenance_id(&part.get(path).bytes()))
    };
    contents.array().iter().any(|content| {
        let parts = content.get("parts");
        if parts.is_array() {
            parts.array().iter().any(reserved)
        } else {
            // Result.Array returns a non-array value as one item.
            parts.kind != Kind::Null && reserved(&parts)
        }
    })
}

/// `antigravitySyntheticToolCallID`.
fn synthetic_call_id(reserved: &[u8]) -> String {
    let sum = Sha256::digest([&b"antigravity-degraded-tool-call\x00"[..], reserved].concat());
    let hex: String = sum[..6].iter().map(|b| format!("{b:02x}")).collect();
    format!("call_{hex}")
}

/// `degradeAntigravityClaudeToolProvenanceIDs`: unresolved reserved IDs become stable
/// synthetic ones; a degraded first call of a turn keeps a bypass signature, later
/// degraded calls lose theirs.
fn degrade_provenance_ids(body: &[u8]) -> (Vec<u8>, usize) {
    let contents = gj::get(body, "request.contents");
    if !contents.is_array() {
        return (body.to_vec(), 0);
    }
    let mut edits = Vec::new();
    for (i, content) in contents.array().iter().enumerate() {
        let parts = content.get("parts");
        if !parts.is_array() {
            continue;
        }
        let mut seen_call = false;
        for (j, part) in parts.array().iter().enumerate() {
            let call = part.get("functionCall");
            if call.exists() {
                let first = !seen_call;
                seen_call = true;
                let id = trim_space(&call.get("id").bytes()).to_vec();
                if !is_claude_provenance_id(&id) {
                    continue;
                }
                let mut updated = part.raw().to_vec();
                gj::set_str(&mut updated, "functionCall.id", synthetic_call_id(&id));
                let signature = part.get("thoughtSignature");
                if signature.exists() && !signature.bytes().is_empty() {
                    if first {
                        gj::set_str(
                            &mut updated,
                            "thoughtSignature",
                            GEMINI_SKIP_THOUGHT_SIGNATURE_VALIDATOR,
                        );
                    } else {
                        gj::delete(&mut updated, "thoughtSignature");
                    }
                }
                edits.push(Replace::new(
                    body,
                    part,
                    format!("request.contents.{i}.parts.{j}"),
                    updated,
                ));
                continue;
            }
            let response = part.get("functionResponse");
            if response.exists() {
                let id = trim_space(&response.get("id").bytes()).to_vec();
                if !is_claude_provenance_id(&id) {
                    continue;
                }
                let mut updated = part.raw().to_vec();
                gj::set_str(&mut updated, "functionResponse.id", synthetic_call_id(&id));
                edits.push(Replace::new(
                    body,
                    part,
                    format!("request.contents.{i}.parts.{j}"),
                    updated,
                ));
            }
        }
    }
    let count = edits.len();
    (replace_values(body.to_vec(), edits), count)
}

/// `antigravityNativePartThoughtSignature`.
pub(crate) fn native_part_signature(part: &Res<'_>) -> Vec<u8> {
    [
        "thoughtSignature",
        "thought_signature",
        "extra_content.google.thought_signature",
    ]
    .iter()
    .map(|path| trim_space(&part.get(path).bytes()).to_vec())
    .find(|s| !s.is_empty())
    .unwrap_or_default()
}

/// `antigravityRepairUnsignedFirstFunctionCalls`: the first function call of a model
/// turn without any signature gets the bypass sentinel.
fn repair_unsigned_first_calls(body: Vec<u8>) -> Vec<u8> {
    let contents = gj::get(&body, "request.contents");
    if !contents.is_array() {
        return body;
    }
    let mut edits = Vec::new();
    for (i, content) in contents.array().iter().enumerate() {
        if !trim_space(&content.get("role").bytes()).eq_ignore_ascii_case(b"model") {
            continue;
        }
        let parts = content.get("parts");
        if !parts.is_array() {
            continue;
        }
        if let Some((j, part)) = parts
            .array()
            .iter()
            .enumerate()
            .find(|(_, p)| p.get("functionCall").exists())
            && native_part_signature(part).is_empty()
        {
            // sjson sets a key inside the part the same way on the part alone.
            let mut updated = part.raw().to_vec();
            gj::set_str(
                &mut updated,
                "thoughtSignature",
                GEMINI_SKIP_THOUGHT_SIGNATURE_VALIDATOR,
            );
            edits.push(Replace::new(
                &body,
                part,
                format!("request.contents.{i}.parts.{j}"),
                updated,
            ));
        }
    }
    drop(contents);
    replace_values(body, edits)
}

/// The cache-independent steps of `prepareAntigravityGeminiReasoningReplayPayload`
/// after replay (`antigravity_replay::prepare`): response roles, degradation of
/// provenance IDs the ledger could not resolve, and the bypass signature on unsigned
/// first calls.
pub(crate) fn repair_history(body: Vec<u8>) -> Vec<u8> {
    let mut updated = normalize_function_response_roles(body);
    if has_provenance_id(&updated) {
        let (degraded, count) = degrade_provenance_ids(&updated);
        tracing::warn!(
            "antigravity executor: replay state missing for {count} tool ID(s); rewriting them to synthetic IDs and continuing without reasoning replay for those calls"
        );
        updated = normalize_function_response_roles(degraded);
    }
    repair_unsigned_first_calls(updated)
}

/// `validateAntigravityRequestSignatures` for Claude clients: Gemini-family models keep
/// only replayable Gemini carriers; Claude models drop thinking blocks without a Claude
/// signature and, in strict bypass mode without the signature cache, invalid ones.
pub(crate) fn validate_request_signatures(model: &str, from: Format, body: &Bytes) -> Bytes {
    // Only a Claude request is rewritten; any other keeps sharing the client's buffer.
    if from != Format::Claude {
        return body.clone();
    }
    Bytes::from(validate_signatures_with(
        model,
        from,
        body,
        crate::cache::signature_cache_enabled(),
        crate::cache::signature_bypass_strict(),
    ))
}

/// [`validate_request_signatures`] under the given signature-cache settings.
pub(super) fn validate_signatures_with(
    model: &str,
    from: Format,
    body: &[u8],
    cache_enabled: bool,
    bypass_strict: bool,
) -> Vec<u8> {
    if from != Format::Claude {
        return body.to_vec();
    }
    if uses_reasoning_replay(model) {
        return crate::xlate::strip_invalid_gemini_signature_thinking_blocks(body);
    }
    let body = sig::strip_invalid_claude_thinking_blocks(
        body,
        sig::ClaudeValidation {
            prefix_only: true,
            ..Default::default()
        },
    );
    if cache_enabled || !bypass_strict {
        return body;
    }
    sig::strip_invalid_claude_thinking_blocks(
        &body,
        sig::ClaudeValidation {
            strict: true,
            ..Default::default()
        },
    )
}

// Gemini signatures and function responses

/// `sanitizeAntigravityGeminiRequestSignatures`: Gemini-family models only.
pub(crate) fn sanitize_gemini_signatures(model: &str, body: Vec<u8>) -> Vec<u8> {
    if !uses_reasoning_replay(model) {
        return body;
    }
    let body = sig::sanitize_gemini_request_thought_signatures(&body, "request.contents");
    normalize_function_response_roles(body)
}

/// `ensureAntigravityGeminiLeadingUserContent`: not for Claude models, whose adapter
/// rejects empty text parts.
pub(crate) fn ensure_leading_user_content(model: &str, body: Vec<u8>) -> Vec<u8> {
    if lower_contains(model, "claude") {
        return body;
    }
    payload::ensure_leading_user_content(body, "request.contents")
}

/// `ensureAntigravityGeminiBoundaryUserContent`: trailing thought-only model turns are
/// dropped first (Go a2718314), so the request does not end on a replayed reasoning
/// turn behind only a synthetic empty user turn.
pub(crate) fn ensure_boundary_user_content(model: &str, body: Vec<u8>) -> Vec<u8> {
    if lower_contains(model, "claude") {
        return body;
    }
    let body = payload::drop_trailing_thought_only_content(body, "request.contents");
    let body = payload::ensure_leading_user_content(body, "request.contents");
    payload::ensure_trailing_user_content(body, "request.contents")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn many_responses_follow_their_calls() {
        const CALLS: usize = 100_000;
        let calls: Vec<String> = (0..CALLS)
            .map(|i| format!(r#"{{"functionCall":{{"id":"c{i}","name":"f"}}}}"#))
            .collect();
        let responses: Vec<String> = (0..CALLS)
            .rev()
            .map(|i| format!(r#"{{"functionResponse":{{"id":"c{i}","name":"f"}}}}"#))
            .collect();
        let body = format!(
            r#"{{"request":{{"contents":[{{"role":"model","parts":[{}]}},{{"role":"user","parts":[{}]}}]}}}}"#,
            calls.join(","),
            responses.join(",")
        );
        let out = normalize_function_response_roles(body.into_bytes());
        let parts = gj::get(&out, "request.contents.1.parts").array();
        assert_eq!(parts.len(), CALLS);
        let in_order = |(i, part): (usize, &Res<'_>)| part.get("functionResponse.id").str() == format!("c{i}");
        assert!(parts.iter().enumerate().all(in_order));
    }
}
