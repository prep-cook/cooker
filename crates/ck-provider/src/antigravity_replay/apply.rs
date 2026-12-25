//! Restoring stored items into a request.

use super::*;

/// A `functionCall` map with gjson's `args.Value()`, marshaled; `None` where Marshal
/// fails (infinite numbers).
fn value_call(name: &[u8], call_id: &[u8], args: &Res<'_>) -> Option<Vec<u8>> {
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

/// `appendAntigravityFunctionCallToModelContent`: a parallel call appended to a model
/// turn; the turn's first call gets the bypass signature when it has none.
pub(super) fn append_call(
    payload: &[u8],
    content: usize,
    name: &[u8],
    call_id: &[u8],
    signature: &[u8],
    args: &Res<'_>,
) -> Option<Vec<u8>> {
    let content_path = format!("request.contents.{content}");
    let parts_path = format!("{content_path}.parts");
    let role = gj::get(payload, &format!("{content_path}.role"));
    let parts = gj::get(payload, &parts_path);
    if !String::from_utf8_lossy(trim_space(&role.bytes())).go_eq_fold("model") || !parts.is_array() {
        return None;
    }
    let mut members = vec![("functionCall", value_call(name, call_id, args)?)];
    let mut signature = signature.to_vec();
    if signature.is_empty() {
        let mut has_call = false;
        parts.each(|_, part| {
            has_call = part.get("functionCall").exists();
            !has_call
        });
        if !has_call {
            signature = BYPASS.to_vec();
        }
    }
    if !signature.is_empty() {
        members.push(("thoughtSignature", quoted(&signature)));
    }
    let mut out = payload.to_vec();
    gj::set_raw(&mut out, &format!("{parts_path}.-1"), object(&members)).then_some(out)
}

/// Every function response under `current` takes the native ID and name.
fn rewrite_response_ids(mut out: Vec<u8>, current: &[u8], native_id: &[u8], native_name: &[u8]) -> Vec<u8> {
    let mut paths = vec![];
    gj::get(&out, "request.contents").each(|content_key, content| {
        content.get("parts").each(|part_key, part| {
            let response = part.get("functionResponse");
            if response.exists() && field(&response, "id") == current {
                paths.push(format!(
                    "request.contents.{}.parts.{}.functionResponse",
                    content_key.int(),
                    part_key.int()
                ));
            }
            true
        });
        true
    });
    for path in paths {
        set_str_go(&mut out, &format!("{path}.id"), native_id);
        set_str_go(&mut out, &format!("{path}.name"), native_name);
    }
    out
}

/// `restoreAntigravityFunctionResponseReplayIdentity`.
pub(super) fn restore_response_identity(
    payload: Vec<u8>,
    current: &[u8],
    native_id: &[u8],
    native_name: &[u8],
) -> Vec<u8> {
    let (current, native_id, native_name) = (trim_space(current), trim_space(native_id), trim_space(native_name));
    if current.is_empty() || native_id.is_empty() || native_name.is_empty() || current == native_id {
        return payload;
    }
    rewrite_response_ids(payload, current, native_id, native_name)
}

/// `antigravityFunctionResponsesCanRestoreID`: no response under `current` names another
/// tool.
fn responses_can_restore_id(payload: &[u8], current: &[u8], native_name: &[u8]) -> bool {
    if current.is_empty() {
        return true;
    }
    let contents = gj::get(payload, "request.contents");
    if !contents.is_array() {
        return false;
    }
    let mut valid = true;
    contents.each(|_, content| {
        content.get("parts").each(|_, part| {
            let response = part.get("functionResponse");
            if !response.exists() || field(&response, "id") != current {
                return true;
            }
            let name = field(&response, "name");
            valid = name.is_empty() || name == b"unknown" || name == native_name;
            valid
        });
        valid
    });
    valid
}

/// `antigravityNativeFunctionCallJSON`.
fn native_call(item: &Res<'_>, fallback_id: &[u8]) -> Option<Vec<u8>> {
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

/// `restoreAntigravityNativeFunctionCallReplay`: one call back to its native identity
/// and, when `allow_signature`, its signature. A call whose ID is neither native nor
/// provenance (and not a schema-matched legacy ID) only gets the signature.
pub(super) fn restore_native_call(
    payload: &[u8],
    content: usize,
    part: usize,
    item: &Res<'_>,
    allow_legacy: bool,
    allow_signature: bool,
) -> Option<Vec<u8>> {
    let part_path = format!("request.contents.{content}.parts.{part}");
    let signature_path = format!("{part_path}.thoughtSignature");
    let current = gj::get(payload, &format!("{part_path}.functionCall"));
    if !current.exists() {
        return None;
    }
    let current_id = field(&current, "id");
    let native_id = field(item, "call_id");
    let native_name = field(item, "name");
    let signature = field(item, "thoughtSignature");
    if !(current_id == native_id || ag::is_claude_provenance_id(&current_id) || allow_legacy) {
        if !allow_signature || signature.is_empty() || has_native_signature(&gj::get(payload, &signature_path).bytes())
        {
            return None;
        }
        let mut out = remove_signature_elsewhere(payload.to_vec(), content as i64, &signature, &part_path);
        return gj::set_str(&mut out, &signature_path, &signature).then_some(out);
    }
    if current_id != native_id && !responses_can_restore_id(payload, &current_id, &native_name) {
        return None;
    }
    let call = native_call(item, &current_id)?;
    let mut out = payload.to_vec();
    if !gj::set_raw(&mut out, &format!("{part_path}.functionCall"), &call) {
        return None;
    }
    for f in SIGNATURE_FIELDS {
        delete_go(&mut out, &format!("{part_path}.{f}"));
    }
    if allow_signature && !signature.is_empty() {
        out = remove_signature_elsewhere(out, content as i64, &signature, &part_path);
        set_str_go(&mut out, &signature_path, &signature);
    }
    if !current_id.is_empty() && !native_id.is_empty() && current_id != native_id {
        out = rewrite_response_ids(out, &current_id, &native_id, &native_name);
    }
    (out != payload).then_some(out)
}

/// `applyAntigravityReasoningReplayItems` (sequential): each eligible item applied to
/// the payload the previous one produced. `None` when nothing changed.
// ponytail: the history is indexed again after each applied item, so restoring n items
// walks the body n times (Go's sequential path does the same; its batch splicer, which
// Go's tests compare with it, does one pass). Port the splicer if replay of long
// histories shows up in request preparation time.
pub(super) fn apply_items(payload: &[u8], items: &[Vec<u8>], schemas: &Schemas) -> Option<Vec<u8>> {
    let mut current = payload.to_vec();
    let mut changed = false;
    let mut next = 0;
    while next < items.len() {
        let index = Index::new(&current);
        let mut updated = None;
        while next < items.len() {
            let item = gj::parse(&items[next]);
            next += 1;
            if index.eligible(&item, schemas)
                && let Some(out) = index.insert(&current, &item, schemas)
            {
                updated = Some(out);
                break;
            }
        }
        drop(index);
        match updated {
            Some(out) => {
                current = out;
                changed = true;
            }
            None => break,
        }
    }
    changed.then_some(current)
}

// ---------------------------------------------------------------------------------------
// Request preparation

/// `prepareAntigravityGeminiReasoningReplayPayload` for Gemini-family models: the
/// ledger's signatures and native calls restored, then the cache-independent history
/// repairs and Go's pairing check. A pairing that only replay broke clears the ledger
/// and sends the original payload; any other broken pairing is a 400 (`Err`), except in a
/// token count.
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
            replayed = apply_items(&payload, &items, &schemas);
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
