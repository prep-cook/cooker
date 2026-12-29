//! Gemini `thoughtSignature` validation (gemini_validation.go).

use super::claude::is_valid_claude_cais_signature;
use super::wire::{self, BYTES, FIXED32, FIXED64, RAW_STD, STD, VARINT};
use super::{Error, err};
use crate::gostr::{lower_bytes, trim_space};
use crate::json::{self, Res};

pub const MAX_GEMINI_THOUGHT_SIGNATURE_LEN: usize = 32 * 1024 * 1024;
/// Sentinel Gemini accepts in place of a missing first-functionCall signature.
pub const GEMINI_SKIP_THOUGHT_SIGNATURE_VALIDATOR: &str = "skip_thought_signature_validator";
pub const GEMINI_CONTEXT_ENGINEERING_BYPASS: &str = "context_engineering_is_the_way_to_go";

/// `IsGeminiThoughtSignatureBypass`.
pub fn is_gemini_bypass(raw: impl AsRef<[u8]>) -> bool {
    let raw = trim_space(raw.as_ref());
    raw == GEMINI_SKIP_THOUGHT_SIGNATURE_VALIDATOR.as_bytes() || raw == GEMINI_CONTEXT_ENGINEERING_BYPASS.as_bytes()
}

pub(super) fn validate_gemini_signature(raw: &[u8]) -> Result<(), Error> {
    let sig = trim_space(raw);
    if sig.is_empty() {
        return err("empty Gemini thought signature");
    }
    if is_valid_claude_cais_signature(sig) {
        return err("invalid Gemini thought signature: detected Claude CAIS signature");
    }
    if is_gemini_bypass(sig) {
        return err("Gemini thought signature bypass sentinel is not allowed");
    }
    let decoded = decode(sig)?;
    if decoded.is_empty() {
        return err("invalid Gemini thought signature: empty decoded payload");
    }
    if !has_known_envelope(&decoded) {
        return err("invalid Gemini thought signature: unknown envelope");
    }
    Ok(())
}

pub(super) fn is_wrapped_signature(raw: &[u8]) -> bool {
    let sig = super::payload_without_provider_prefix(raw);
    sig.starts_with(b"E") && decode(sig).is_ok_and(|decoded| has_known_envelope(&decoded))
}

fn decode(sig: &[u8]) -> Result<Vec<u8>, Error> {
    if sig.len() > MAX_GEMINI_THOUGHT_SIGNATURE_LEN {
        return err(format!(
            "Gemini thought signature exceeds maximum length ({MAX_GEMINI_THOUGHT_SIGNATURE_LEN} bytes)"
        ));
    }
    match STD.decode(sig) {
        Ok(decoded) => Ok(decoded),
        Err(std_err) => RAW_STD.decode(sig).map_err(|_| {
            Error(format!(
                "invalid Gemini thought signature: base64 decode failed: {std_err}"
            ))
        }),
    }
}

/// The Gemini part (or `request.` wrapped) contents array and its path.
pub(crate) fn contents(body: &[u8]) -> (Res<'_>, &'static str) {
    let contents = json::get(body, "contents");
    if contents.exists() {
        return (contents, "contents");
    }
    (json::get(body, "request.contents"), "request.contents")
}

/// `ValidateGeminiFunctionCallPairing`: every functionCall group is answered by the
/// next content with matching functionResponse parts.
pub fn validate_gemini_function_call_pairing(body: &[u8]) -> Result<(), Error> {
    struct Call {
        id: Vec<u8>,
        name: Vec<u8>,
        path: String,
    }
    let (contents, path) = contents(body);
    if !contents.is_array() {
        return Ok(());
    }
    let mut pending: Vec<Call> = Vec::new();
    let mut result = Ok(());
    let mut i = 0usize;
    contents.each(|_, content| {
        let index = i;
        i += 1;
        let parts = content.get("parts");
        if !parts.is_array() || parts.raw() == b"[]" || !parts.get("0").exists() {
            if !pending.is_empty() {
                result = err(format!(
                    "{path}[{index}]: content appears before {} pending functionResponse part(s)",
                    pending.len()
                ));
            }
            return result.is_ok();
        }
        let mut calls = Vec::new();
        let mut responses = Vec::new();
        for (j, part) in parts.array().iter().enumerate() {
            let part_path = format!("{path}[{index}].parts[{j}]");
            let call = part.get("functionCall");
            if call.exists() {
                let name = call.get("name").bytes().into_owned();
                if name.is_empty() {
                    result = err(format!("{part_path}: missing functionCall.name"));
                    return false;
                }
                calls.push(Call {
                    id: call.get("id").bytes().into_owned(),
                    name,
                    path: part_path.clone(),
                });
            }
            let response = part.get("functionResponse");
            if response.exists() {
                responses.push((
                    response.get("id").bytes().into_owned(),
                    response.get("name").bytes().into_owned(),
                    part_path,
                ));
            }
        }
        if !calls.is_empty() && !responses.is_empty() {
            result = err(format!(
                "{path}[{index}]: functionCall and functionResponse parts must not be interleaved in the same content"
            ));
            return false;
        }
        if !calls.is_empty() && !pending.is_empty() {
            result = err(format!(
                "{path}[{index}]: functionCall appears before {} pending functionResponse part(s)",
                pending.len()
            ));
            return false;
        }
        if !calls.is_empty() {
            pending = calls;
            return true;
        }
        if responses.is_empty() {
            if !pending.is_empty() && lower_bytes(trim_space(&content.get("role").bytes())) == "model" {
                result = err(format!(
                    "{path}[{index}]: model content appears before {} pending functionResponse part(s)",
                    pending.len()
                ));
            }
            return result.is_ok();
        }
        if pending.is_empty() {
            result = err(format!(
                "{path}[{index}]: functionResponse without preceding functionCall"
            ));
            return false;
        }
        if responses.len() != pending.len() {
            result = err(format!(
                "{path}[{index}]: functionResponse count {} does not match pending functionCall count {}",
                responses.len(),
                pending.len()
            ));
            return false;
        }
        for ((response_id, response_name, part_path), call) in responses.iter().zip(&pending) {
            let failure = if !call.id.is_empty() && response_id.is_empty() {
                Some(format!("{part_path}: missing functionResponse.id for {}", call.path))
            } else if !call.id.is_empty() && *response_id != call.id {
                Some(format!(
                    "{part_path}: functionResponse.id {} does not match functionCall.id {} at {}",
                    crate::gostr::quote(response_id),
                    crate::gostr::quote(&call.id),
                    call.path
                ))
            } else if response_name.is_empty() {
                Some(format!("{part_path}: missing functionResponse.name"))
            } else if !call.name.is_empty() && *response_name != call.name {
                Some(format!(
                    "{part_path}: functionResponse.name {} does not match functionCall.name {} at {}",
                    crate::gostr::quote(response_name),
                    crate::gostr::quote(&call.name),
                    call.path
                ))
            } else {
                None
            };
            if let Some(message) = failure {
                result = err(message);
                return false;
            }
        }
        pending.clear();
        true
    });
    result
}

fn has_known_envelope(decoded: &[u8]) -> bool {
    field2_field1_value(decoded)
        .is_some_and(|value| opaque_payload(value) || is_ascii_uuid(value) || tool_invocation_payload(value))
}

fn field2_field1_value(decoded: &[u8]) -> Option<&[u8]> {
    let ((num, typ), n) = wire::consume_tag(decoded).ok()?;
    if num != 2 || typ != BYTES {
        return None;
    }
    let (container, m) = wire::consume_bytes(&decoded[n..]).ok()?;
    if n + m != decoded.len() {
        return None;
    }
    let ((num, typ), n) = wire::consume_tag(container).ok()?;
    if num != 1 || typ != BYTES {
        return None;
    }
    let (value, m) = wire::consume_bytes(&container[n..]).ok()?;
    (n + m == container.len()).then_some(value)
}

fn opaque_payload(value: &[u8]) -> bool {
    value.first() == Some(&0x01)
}

fn tool_invocation_payload(value: &[u8]) -> bool {
    if value.is_empty() {
        return false;
    }
    let mut offset = 0;
    let mut tink = false;
    while offset < value.len() {
        let Ok(((_, typ), n)) = wire::consume_tag(&value[offset..]) else {
            return false;
        };
        offset += n;
        let consumed = match typ {
            VARINT => wire::consume_varint(&value[offset..]).map(|(_, n)| n),
            BYTES => wire::consume_bytes(&value[offset..]).map(|(v, n)| {
                tink |= opaque_payload(v);
                n
            }),
            FIXED32 => wire::consume_fixed32(&value[offset..]).map(|(_, n)| n),
            FIXED64 => wire::consume_fixed64(&value[offset..]).map(|(_, n)| n),
            _ => return false,
        };
        match consumed {
            Ok(n) => offset += n,
            Err(_) => return false,
        }
    }
    tink && offset == value.len()
}

fn is_ascii_uuid(decoded: &[u8]) -> bool {
    super::claude::is_canonical_uuid(decoded)
}
