//! Canonical forms and identity keys of calls and parts.

use super::*;

/// `strings.TrimSpace(r.Get(path).String())`.
pub(super) fn field(r: &Res<'_>, path: &str) -> Vec<u8> {
    trim_space(&r.get(path).bytes()).to_vec()
}

pub(super) fn text(r: &Res<'_>) -> String {
    String::from_utf8_lossy(trim_space(&r.bytes())).into_owned()
}

pub(super) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(super) fn is_model(content: &Res<'_>) -> bool {
    String::from_utf8_lossy(&field(content, "role")).go_eq_fold("model")
}

/// `antigravityHasNativeThoughtSignature`.
pub(super) fn has_native_signature(signature: &[u8]) -> bool {
    let signature = trim_space(signature);
    !signature.is_empty() && signature != BYPASS
}

/// `out, _ = sjson.SetBytes(out, path, value)`: sjson returns nil on error.
pub(super) fn set_str_go(out: &mut Vec<u8>, path: &str, value: &[u8]) {
    if !gj::set_str(out, path, value) {
        out.clear();
    }
}

/// `out, _ = sjson.DeleteBytes(out, path)`.
pub(super) fn delete_go(out: &mut Vec<u8>, path: &str) {
    if !gj::delete(out, path) {
        out.clear();
    }
}

/// A JSON string as `json.Marshal` writes it.
pub(super) fn quoted(s: &[u8]) -> Vec<u8> {
    let mut out = vec![];
    gj::marshal_str(&mut out, s, true);
    out
}

/// `json.Marshal` of a Go map with these members, given in sorted key order.
pub(super) fn object(members: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut out = vec![b'{'];
    for (i, (key, value)) in members.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        out.extend(quoted(key.as_bytes()));
        out.push(b':');
        out.extend_from_slice(value);
    }
    out.push(b'}');
    out
}

/// `antigravityCanonicalReplayJSON`: Go's decode-then-marshal, else the trimmed text.
pub(super) fn canonical(raw: &[u8]) -> Vec<u8> {
    match GoValue::parse_f64(raw) {
        Some(value) => value.marshal(),
        None => trim_space(raw).to_vec(),
    }
}

/// `antigravityFunctionCallKey`.
pub(super) fn call_key(name: &[u8], args: &[u8], call_id: &[u8]) -> Vec<u8> {
    let name = trim_space(name);
    if name.is_empty() {
        return vec![];
    }
    let args = if trim_space(args).is_empty() {
        args.to_vec()
    } else {
        canonical(args)
    };
    let sum = Sha256::digest([name, b"\x00", &args, b"\x00", call_id].concat());
    format!("fc:{}", hex(&sum[..8])).into_bytes()
}

/// `antigravityReplayToolCallKeysFromPart`: the call's key with its own ID, if named.
pub(super) fn tool_call_key(call: &Res<'_>) -> Option<Vec<u8>> {
    let call = gj::parse(call.raw());
    let mut call_id = field(&call, "call_id");
    if call_id.is_empty() {
        call_id = field(&call, "id");
    }
    let name = field(&call, "name");
    if name.is_empty() {
        return None;
    }
    let key = call_key(&name, call.get("args").raw(), &call_id);
    (!key.is_empty()).then_some(key)
}

pub(super) fn tool_use_id(call_id: &[u8], name: &[u8], args: &[u8]) -> Vec<u8> {
    crate::xlate::gemini_claude_tool_use_id(call_id, name, args)
}

pub(super) fn text_hash(kind: &str, text: &[u8]) -> String {
    hex(&Sha256::digest([kind.as_bytes(), b"\x00", text].concat()))
}

/// `antigravityReplayPartFingerprint`: the kind and hash of a text part, else empty.
pub(super) fn fingerprint(part: &Res<'_>) -> (&'static str, String) {
    if part.get("functionCall").exists() || part.get("functionResponse").exists() || sig::is_server_tool_part(part) {
        return ("", String::new());
    }
    let text = part.get("text");
    if !text.exists() {
        return ("", String::new());
    }
    let kind = if part.get("thought").bool() { "thought" } else { "text" };
    (kind, text_hash(kind, &text.bytes()))
}

/// Each part's [`fingerprint`] and how many earlier parts share it
/// (`antigravityReplayPartOccurrence`), in one pass.
pub(super) fn part_fingerprints(parts: &[Res<'_>]) -> Vec<(&'static str, String, i64)> {
    let mut seen = HashMap::new();
    parts
        .iter()
        .map(|part| {
            let (kind, hash) = fingerprint(part);
            let count = seen.entry((kind, hash.clone())).or_insert(0_i64);
            *count += 1;
            (kind, hash, *count - 1)
        })
        .collect()
}

/// `antigravitySetReplayItemContextHashValue`.
pub(super) fn with_context_hash(mut item: Vec<u8>, hash: &str) -> Vec<u8> {
    if !hash.is_empty() {
        set_str_go(&mut item, "contextHash", hash.as_bytes());
    }
    item
}

/// `buildAntigravityThoughtSignatureItem` (`%q` is strconv.Quote).
pub(super) fn signature_item(content: i64, part: i64, signature: &[u8], kind: &str, hash: &str) -> Vec<u8> {
    let mut item = format!(
        r#"{{"type":"thought_signature","thoughtSignature":{},"contentIndex":{content},"partIndex":{part}}}"#,
        crate::gostr::quote(signature)
    )
    .into_bytes();
    if !kind.is_empty() {
        set_str_go(&mut item, "targetKind", kind.as_bytes());
    }
    if !hash.is_empty() {
        set_str_go(&mut item, "targetHash", hash.as_bytes());
    }
    item
}

/// `buildAntigravityFunctionCallPartItem`: `json.Marshal` of the item map; `None` when
/// Marshal fails on invalid raw arguments.
pub(super) fn call_item(content: i64, part: i64, occurrence: i64, call: &Res<'_>, signature: &[u8]) -> Option<Vec<u8>> {
    let mut members = vec![];
    let args = call.get("args");
    if args.exists() {
        if args.kind == Kind::String {
            members.push(("args", quoted(&args.bytes())));
        } else {
            if !gj::std_valid(args.raw()) {
                return None;
            }
            members.push(("args", gj::compact(args.raw(), true)));
        }
    }
    let id = field(call, "id");
    if !id.is_empty() {
        members.push(("call_id", quoted(&id)));
    }
    members.push(("contentIndex", content.to_string().into_bytes()));
    members.push(("name", quoted(&call.get("name").bytes())));
    members.push(("partIndex", part.to_string().into_bytes()));
    members.push(("targetOccurrence", occurrence.to_string().into_bytes()));
    if !signature.is_empty() {
        members.push(("thoughtSignature", quoted(signature)));
    }
    members.push(("type", quoted(b"function_call_part")));
    Some(object(&members))
}
