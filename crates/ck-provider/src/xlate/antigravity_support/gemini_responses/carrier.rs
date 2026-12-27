//! Gemini signature carriers in Responses input items.

use super::*;

pub(crate) const BYPASS_SIGNATURE: &[u8] = b"skip_thought_signature_validator";

const CARRIER_PREFIX: &[u8] = b"cpa-gemini-responses-carrier-v1:";

pub(crate) const NEXT: &str = "next";

pub(crate) const PREVIOUS: &str = "previous";

pub(crate) const STANDALONE: &str = "standalone";

pub(crate) const TEXT: &str = "text";

pub(crate) const FUNCTION: &str = "function";

pub(crate) const ANY: &str = "any";

pub(super) const DIRECTION_FIELD: &str = "_cpa_reasoning_direction";

const TARGET_FIELD: &str = "_cpa_reasoning_target";

pub(super) const SIGNATURE_FIELD: &str = "_cpa_reasoning_signature";

pub(super) const SUMMARY_FIELD: &str = "_cpa_reasoning_summary";

pub(crate) fn go_base64(padded: bool) -> base64::engine::GeneralPurpose {
    use base64::engine::{DecodePaddingMode, GeneralPurposeConfig};
    base64::engine::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        GeneralPurposeConfig::new()
            .with_encode_padding(padded)
            .with_decode_allow_trailing_bits(true)
            .with_decode_padding_mode(if padded {
                DecodePaddingMode::RequireCanonical
            } else {
                DecodePaddingMode::RequireNone
            }),
    )
}

pub(crate) fn go_base64_decode(input: &[u8], padded: bool) -> Option<Vec<u8>> {
    let input: Vec<u8> = input.iter().copied().filter(|&c| c != b'\r' && c != b'\n').collect();
    go_base64(padded).decode(input).ok()
}

/// encodeGeminiResponsesCarrier.
pub(crate) fn encode_carrier(raw_signature: &[u8], direction: &str, target: &str) -> Vec<u8> {
    let raw = trim_space(raw_signature);
    if raw.is_empty() {
        return vec![];
    }
    let mut out = CARRIER_PREFIX.to_vec();
    out.extend_from_slice(direction.as_bytes());
    out.push(b':');
    out.extend_from_slice(target.as_bytes());
    out.push(b':');
    out.extend_from_slice(go_base64(false).encode(raw).as_bytes());
    out
}

pub(super) struct Decoded {
    pub(super) signature: Vec<u8>,
    pub(super) direction: Vec<u8>,
    pub(super) target: Vec<u8>,
    marked: bool,
    pub(super) ok: bool,
}

/// decodeGeminiResponsesCarrier.
pub(super) fn decode_carrier(raw_signature: &[u8]) -> Decoded {
    let raw = trim_space(raw_signature);
    let fail = Decoded {
        signature: vec![],
        direction: vec![],
        target: vec![],
        marked: true,
        ok: false,
    };
    let Some(rest) = raw.strip_prefix(CARRIER_PREFIX) else {
        return Decoded {
            signature: raw.to_vec(),
            direction: vec![],
            target: vec![],
            marked: false,
            ok: true,
        };
    };
    if raw.len() > sig::MAX_GEMINI_THOUGHT_SIGNATURE_LEN * 4 / 3 + 1024 {
        return fail;
    }
    let mut fields = rest.splitn(3, |&c| c == b':');
    let (Some(direction), Some(target), Some(payload)) = (fields.next(), fields.next(), fields.next()) else {
        return fail;
    };
    if ![NEXT, PREVIOUS, STANDALONE].iter().any(|d| d.as_bytes() == direction)
        || ![TEXT, FUNCTION, ANY].iter().any(|t| t.as_bytes() == target)
    {
        return fail;
    }
    match go_base64_decode(payload, false) {
        Some(decoded) if !decoded.is_empty() && !decoded.starts_with(CARRIER_PREFIX) => Decoded {
            signature: decoded,
            direction: direction.to_vec(),
            target: target.to_vec(),
            marked: true,
            ok: true,
        },
        _ => fail,
    }
}

/// compatibleGeminiResponsesCarrierSignature: a Gemini-compatible, non-bypass signature.
pub(crate) fn compatible_carrier_signature(raw: &[u8], target: &[u8]) -> Option<Vec<u8>> {
    let kind = if target == FUNCTION.as_bytes() {
        BlockKind::GeminiFunctionCall
    } else {
        BlockKind::GeminiModelPart
    };
    let normalized = sig::compatible_signature_for_provider_block(Provider::Gemini, raw, kind)?;
    if sig::is_gemini_bypass(sig::payload_without_provider_prefix(normalized.as_bytes())) {
        return None;
    }
    Some(normalized.into_bytes())
}

pub(super) fn field<'a>(item: &Res<'a>, path: &str) -> Cow<'a, [u8]> {
    item.get(path).bytes()
}

pub(super) fn trimmed(item: &Res<'_>, path: &str) -> Vec<u8> {
    trim_space(&field(item, path)).to_vec()
}

pub(super) fn item_type(item: &Res<'_>) -> Vec<u8> {
    field(item, "type").into_owned()
}

pub(super) fn direction(item: &Res<'_>) -> Vec<u8> {
    field(item, DIRECTION_FIELD).into_owned()
}

pub(super) fn target(item: &Res<'_>) -> Vec<u8> {
    field(item, TARGET_FIELD).into_owned()
}

pub(super) fn is(value: &[u8], token: &str) -> bool {
    value == token.as_bytes()
}

pub(super) fn is_tool_call(item: &Res<'_>) -> bool {
    matches!(item_type(item).as_slice(), b"function_call" | b"custom_tool_call")
}

pub(super) fn is_tool_output(item: &Res<'_>) -> bool {
    matches!(
        item_type(item).as_slice(),
        b"function_call_output" | b"custom_tool_call_output"
    )
}

/// isOpenAIResponsesDetachedCarrier: a signature-only reasoning item.
pub(super) fn is_detached_carrier(item: &Res<'_>) -> bool {
    item_type(item) == b"reasoning"
        && !trimmed(item, "encrypted_content").is_empty()
        && trimmed(item, "summary.0.text").is_empty()
}

fn semantic_target(item: &Res<'_>) -> &'static str {
    match item_type(item).as_slice() {
        b"function_call" | b"custom_tool_call" => return FUNCTION,
        b"reasoning" if !trimmed(item, "summary.0.text").is_empty() => return TEXT,
        _ => {}
    }
    if assistant_visible_text(item).is_some() {
        TEXT
    } else {
        ""
    }
}

/// Per item, the target kind a carrier finds before and after it: that of the nearest item
/// which is not a detached carrier, `""` when there is none.
fn neighbour_kinds(items: &[Res<'_>]) -> (Vec<&'static str>, Vec<&'static str>) {
    // `Some` for the items that end a walk over carriers.
    let stops: Vec<Option<&'static str>> = items
        .iter()
        .map(|item| {
            let kind = semantic_target(item);
            (!kind.is_empty() || !is_detached_carrier(item)).then_some(kind)
        })
        .collect();
    let nearest = |last: &mut &'static str, stop: &Option<&'static str>| {
        let found = *last;
        *last = stop.unwrap_or(found);
        Some(found)
    };
    let before = stops.iter().scan("", nearest).collect();
    let mut after: Vec<_> = stops.iter().rev().scan("", nearest).collect();
    after.reverse();
    (before, after)
}

fn has_internal_carrier_fields(item: &Res<'_>) -> bool {
    [DIRECTION_FIELD, TARGET_FIELD, SIGNATURE_FIELD, SUMMARY_FIELD]
        .iter()
        .any(|f| item.get(*f).exists())
}

/// stripGeminiResponsesCarrierMetadata: `json.Unmarshal` into `map[string]json.RawMessage`,
/// drop the internal fields, `json.Marshal` (sorted keys, compacted HTML-escaped values;
/// the last duplicate key wins).
fn strip_carrier_metadata(raw: &[u8]) -> Option<Vec<u8>> {
    if !gj::std_valid(raw) {
        return None;
    }
    let root = gj::parse(raw);
    if !root.is_object() {
        return None;
    }
    let mut fields: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    root.each(|key, value| {
        let key = gj::go_unquote(&key.raw).map(String::into_bytes).unwrap_or_default();
        fields.insert(key, value.raw.to_vec());
        true
    });
    for f in [DIRECTION_FIELD, TARGET_FIELD, SIGNATURE_FIELD, SUMMARY_FIELD] {
        fields.remove(f.as_bytes());
    }
    let mut out = vec![b'{'];
    for (i, (key, value)) in fields.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        gj::marshal_str(&mut out, key, true);
        out.push(b':');
        out.extend_from_slice(&gj::compact(value, true));
    }
    out.push(b'}');
    Some(out)
}

pub(super) fn owned(raw: &[u8]) -> Res<'static> {
    gj::parse(raw).into_owned()
}

/// normalizeGeminiResponsesCarriers: decodes carriers, keeps those whose signature is
/// Gemini-compatible and whose neighbour matches, and reports whether any valid carrier
/// (or compatible raw signature) is present.
pub(super) fn normalize_carriers<'a>(items: &[Res<'a>]) -> (Vec<Res<'a>>, bool) {
    let mut normalized = Vec::with_capacity(items.len());
    let mut has_valid = false;
    // Read once, at the first carrier that looks for a neighbour.
    let mut neighbours = None;
    for (index, original) in items.iter().enumerate() {
        let mut item = original.clone();
        let mut item_json: Option<Vec<u8>> = None;
        if has_internal_carrier_fields(original)
            && let Some(stripped) = strip_carrier_metadata(&original.raw)
        {
            item = owned(&stripped);
            item_json = Some(stripped);
        }
        if item_type(&item) != b"reasoning" {
            normalized.push(item);
            continue;
        }
        let mut item_json = item_json.unwrap_or_else(|| item.raw.to_vec());
        let raw_signature = trimmed(&item, "encrypted_content");
        let decoded = decode_carrier(&raw_signature);
        if !decoded.marked {
            if !raw_signature.is_empty() {
                has_valid |= compatible_carrier_signature(&raw_signature, ANY.as_bytes()).is_some();
            }
            normalized.push(item);
            continue;
        }
        let (direction, target) = (decoded.direction, decoded.target);
        let mut signature = None;
        if decoded.ok {
            signature = compatible_carrier_signature(&decoded.signature, &target);
        }
        let mut ok = signature.is_some();
        // geminiResponsesCarrierMatchesAdjacent: the neighbour has the carrier's target kind.
        if ok && !is(&direction, STANDALONE) {
            let (before, after) = neighbours.get_or_insert_with(|| neighbour_kinds(items));
            let kind = if is(&direction, PREVIOUS) {
                before[index]
            } else {
                after[index]
            };
            ok = !kind.is_empty() && (is(&target, ANY) || is(&target, kind));
        }
        let has_summary = !trimmed(&item, "summary.0.text").is_empty();
        let valid_summary_carrier = has_summary
            && ((is(&direction, STANDALONE) && (is(&target, TEXT) || is(&target, ANY))) || is(&direction, NEXT));
        if !ok || (!is_detached_carrier(&item) && !valid_summary_carrier) {
            if !has_summary {
                continue;
            }
            gj::delete(&mut item_json, "encrypted_content");
            normalized.push(owned(&item_json));
            continue;
        }
        has_valid = true;
        gj::set_str(&mut item_json, "encrypted_content", signature.unwrap_or_default());
        gj::set_str(&mut item_json, DIRECTION_FIELD, &direction);
        gj::set_str(&mut item_json, TARGET_FIELD, &target);
        normalized.push(owned(&item_json));
    }
    (normalized, has_valid)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Carriers look past each other to the call they sign, in both directions.
    #[test]
    fn long_runs_of_carriers_find_their_neighbour() {
        const CARRIERS: usize = 30_000;
        const SIGNATURE: &[u8] = b"EjQKMgEMOdbHO0Gd+c9Mxk4ELwPGbpCEcp2mFfYYLix2UVtBH3fL8GECc4+JITVnHF4qZDsA";
        let carrier = |direction: &str| {
            let mut item = br#"{"type":"reasoning","summary":[]}"#.to_vec();
            let encoded = encode_carrier(SIGNATURE, direction, FUNCTION);
            gj::set_str(&mut item, "encrypted_content", encoded);
            item
        };
        let mut raws = vec![carrier(NEXT); CARRIERS];
        raws.push(br#"{"type":"function_call","call_id":"c","name":"f"}"#.to_vec());
        raws.extend(vec![carrier(PREVIOUS); CARRIERS]);
        raws.push(br#"{"type":"message","role":"user","content":"m"}"#.to_vec());
        // No call follows this one, so it is dropped.
        raws.push(carrier(NEXT));
        let items: Vec<Res<'_>> = raws.iter().map(|raw| gj::parse(raw)).collect();
        let (kept, valid) = normalize_carriers(&items);
        assert!(valid);
        assert_eq!(kept.len(), 2 * CARRIERS + 2);
        assert_eq!(trimmed(&kept[0], "encrypted_content"), SIGNATURE);
        assert_eq!(item_type(&kept[2 * CARRIERS + 1]), b"message");
    }
}
