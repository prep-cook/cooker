//! Restoring stored items into a request.

use super::*;

/// A `functionCall` map with gjson's `args.Value()`, marshaled; `None` where Marshal
/// fails (infinite numbers).
pub(super) fn value_call(name: &[u8], call_id: &[u8], args: &Res<'_>) -> Option<Vec<u8>> {
    let mut members = vec![];
    if args.exists() {
        members.push(("args", AnyValue::from_res(args).marshal()?));
    }
    if !call_id.is_empty() {
        members.push(("id", quoted(call_id)));
    }
    members.push(("name", quoted(name)));
    Some(object(&members))
}

/// `insertAntigravityModelFunctionCallBeforeContent`: a model turn with the call before
/// content `before`. The whole contents array is re-marshaled, as Go does.
pub(super) fn insert_call_before(
    payload: &[u8],
    before: usize,
    name: &[u8],
    call_id: &[u8],
    signature: &[u8],
    args: &Res<'_>,
) -> Option<Vec<u8>> {
    let contents = gj::get(payload, "request.contents");
    if !contents.is_array() {
        return None;
    }
    let contents = contents.array();
    if before > contents.len() {
        return None;
    }
    let signature = if signature.is_empty() { BYPASS } else { signature };
    let part = object(&[
        ("functionCall", value_call(name, call_id, args)?),
        ("thoughtSignature", quoted(signature)),
    ]);
    let added = object(&[("parts", [b"[", &part[..], b"]"].concat()), ("role", quoted(b"model"))]);
    let mut items = Vec::with_capacity(contents.len() + 1);
    for content in &contents[..before] {
        items.push(AnyValue::from_res(content).marshal()?);
    }
    items.push(added);
    for content in &contents[before..] {
        items.push(AnyValue::from_res(content).marshal()?);
    }
    let mut out = payload.to_vec();
    gj::set_raw(&mut out, "request.contents", gj::join(&items)).then_some(out)
}

/// `restoreAntigravityFunctionResponseReplayIdentity`: every function response under
/// `current` takes the native ID and name, each rewritten on its own and all put back in
/// one pass.
pub(super) fn restore_response_identity(
    payload: Vec<u8>,
    current: &[u8],
    native_id: &[u8],
    native_name: &[u8],
) -> Vec<u8> {
    if current == native_id {
        return payload;
    }
    let mut edits = vec![];
    gj::get(&payload, "request.contents").each(|_, content| {
        content.get("parts").each(|_, part| {
            let response = part.get("functionResponse");
            if response.exists() && field(&response, "id") == current {
                let mut new = response.raw().to_vec();
                set_str_go(&mut new, "id", native_id);
                set_str_go(&mut new, "name", native_name);
                edits.push((response.index..response.index + response.raw().len(), new));
            }
            true
        });
        true
    });
    crate::replay::splice(&payload, &edits)
}

/// `antigravityNativeFunctionCallJSON`.
pub(super) fn native_call(item: &Res<'_>, fallback_id: &[u8]) -> Option<Vec<u8>> {
    let name = field(item, "name");
    let args = item.get("args");
    if name.is_empty() || !args.exists() {
        return None;
    }
    let mut call = br#"{"name":""}"#.to_vec();
    set_str_go(&mut call, "name", &name);
    let mut call_id = field(item, "call_id");
    if call_id.is_empty() {
        call_id = fallback_id.to_vec();
    }
    if !call_id.is_empty() {
        set_str_go(&mut call, "id", &call_id);
    }
    let ok = if args.kind == Kind::String {
        let text = args.bytes();
        let parsed = gj::parse(&text);
        if parsed.exists() {
            gj::set_raw(&mut call, "args", parsed.raw())
        } else {
            gj::set_str(&mut call, "args", &text)
        }
    } else {
        gj::set_raw(&mut call, "args", args.raw())
    };
    if !ok {
        call.clear();
    }
    Some(call)
}

/// The most bytes one request's replay reads and rewrites: each turn it restores into, the
/// responses it renames and any context hashed a second time. A response is charged for the
/// call it answers only, so parallel results of any size a request can hold stay far below
/// the bound; only a request arranged so that item after item reworks the same large part
/// of the history passes it.
pub(super) const MAX_REPLAY_WORK: usize = 1 << 31;

/// `applyAntigravityReasoningReplayItems`: each eligible item applied to what the items
/// before it left. `None` when nothing changed; `Err` past `limit` bytes of work.
pub(super) fn replay_items(
    payload: &[u8],
    items: &[Vec<u8>],
    schemas: &Schemas,
    limit: usize,
) -> Result<Option<Vec<u8>>, String> {
    let mut current = payload.to_vec();
    let (mut changed, mut next, mut work) = (false, 0, 0);
    while next < items.len() {
        // One index serves every item until one adds a content.
        let mut index = Index::new(&current);
        let (mut edited, mut rebuilt) = (false, None);
        while next < items.len() && rebuilt.is_none() {
            let item = gj::parse(&items[next]);
            next += 1;
            if index.eligible(&item, schemas)
                && let Some(edit) = index.insert(&item, schemas)
            {
                changed = true;
                match edit {
                    Edit::Parts { grown, parts } => {
                        edited = true;
                        index.rewrite(grown, parts);
                    }
                    Edit::Payload(payload) => rebuilt = Some(payload),
                }
            }
            if work + index.work.get() > limit {
                return Err("antigravity executor: this history is too large to replay".into());
            }
        }
        work += index.work.get();
        let updated = rebuilt.or_else(|| edited.then(|| index.payload()));
        drop(index);
        if let Some(updated) = updated {
            current = updated;
        }
    }
    Ok(changed.then_some(current))
}

/// [`replay_items`] within the bound, as the recorded cases call it.
#[cfg(test)]
pub(super) fn apply_items(payload: &[u8], items: &[Vec<u8>], schemas: &Schemas) -> Option<Vec<u8>> {
    replay_items(payload, items, schemas, MAX_REPLAY_WORK).expect("within the work bound")
}

// ---------------------------------------------------------------------------------------
// Request preparation

/// `prepareAntigravityGeminiReasoningReplayPayload` for Gemini-family models: the
/// ledger's signatures and native calls restored, then the cache-independent history
/// repairs and Go's pairing check. A replay past [`MAX_REPLAY_WORK`] is refused. A pairing
/// that only replay broke clears the ledger and sends the original payload; any other
/// broken pairing is a 400 (`Err`), except in a token count.
pub(crate) fn prepare(req: &ExecRequest, model: &str, payload: Vec<u8>) -> Result<(Vec<u8>, Scope), String> {
    if !ag::uses_reasoning_replay(model) {
        return Ok((payload, Scope::default()));
    }
    let mut scope = scope_from_request(req, model, &payload);
    let mut replayed = None;
    if scope.valid() {
        let (items, snapshot) = cache::replay_get_with_snapshot(&scope.model, &scope.session);
        scope.snapshot = snapshot;
        if let Some(items) = items.filter(|items| !items.is_empty()) {
            let schemas = if req.source_format == Format::Claude {
                tool_schemas(&[&req.original_body, &req.body])
            } else {
                Schemas::new()
            };
            replayed = replay_items(&payload, &items, &schemas, MAX_REPLAY_WORK)?;
        }
    }
    let (working, original) = match replayed {
        Some(updated) => (updated, Some(payload)),
        None => (payload, None),
    };
    let updated = ag::repair_history(working);
    let Err(error) = sig::validate_gemini_function_call_pairing(&updated) else {
        return Ok((updated, scope));
    };
    // A count takes a fragment of a conversation: there is no history to hold complete.
    if req.operation == Operation::CountTokens {
        return Ok((original.unwrap_or(updated), scope));
    }
    if let Some(original) = original
        && sig::validate_gemini_function_call_pairing(&original).is_ok()
        && scope.valid()
    {
        scope.clear();
        tracing::warn!(
            "antigravity executor: reasoning replay broke Gemini function call pairing ({error}); degrading to original payload"
        );
        return Ok((original, scope));
    }
    Err(format!(
        "antigravity executor: invalid Gemini function call history: {error}"
    ))
}

/// `clearAntigravityReasoningReplayOnInvalidSignature`: a 400 that mentions a signature
/// drops the ledger entry the request read.
pub(crate) fn clear_on_invalid_signature(scope: &Scope, status: u16, body: &[u8]) {
    // "thoughtsignature" and "thought_signature" both contain "signature".
    if scope.valid() && status == 400 && lower_bytes(body).contains("signature") {
        scope.clear();
    }
}
