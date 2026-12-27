//! Claude thinking signatures: single-layer `E…` (protobuf, first byte 0x12), double-layer
//! `R…` (base64 of the `E` form), CAIS/CAQS `C…` (first byte 0x08) and Antigravity's
//! double-layer CAQS `Q…` (base64 of a `C` form) (claude_validation.go,
//! claude_antigravity_validation.go, claude.go).

use super::wire::{self, BYTES, STD, STD_STRICT, VARINT, WireError};
use super::{Error, ascii, err};
use crate::gostr::{quote, trim_space};
use crate::json;

mod cais;
pub use cais::{
    inspect_antigravity_claude_caqs_signature, inspect_claude_cais_signature, is_valid_claude_cais_signature,
};

pub const MAX_CLAUDE_THINKING_SIGNATURE_LEN: usize = 32 * 1024 * 1024;

/// `ClaudeSignatureValidationOptions`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClaudeValidation {
    /// Only check for an `E`/`R` prefix after an optional cache prefix.
    pub prefix_only: bool,
    /// Require the full Claude protobuf tree.
    pub strict: bool,
}

impl ClaudeValidation {
    pub const STRICT: Self = Self {
        prefix_only: false,
        strict: true,
    };
}

/// `IsValidClaudeThinkingSignature`.
pub fn is_valid_claude_thinking_signature(raw: impl AsRef<[u8]>, opt: ClaudeValidation) -> bool {
    let raw = raw.as_ref();
    if opt.prefix_only {
        return has_claude_thinking_signature_prefix(raw);
    }
    normalize_claude_thinking_signature(raw, opt).is_ok()
}

/// `HasClaudeThinkingSignaturePrefix`: an `E`/`R` prefix, or a structurally valid `Q`
/// envelope.
pub fn has_claude_thinking_signature_prefix(raw: impl AsRef<[u8]>) -> bool {
    let sig = strip_cache_prefix(raw.as_ref());
    match sig.first() {
        Some(b'Q') => inspect_antigravity_claude_caqs_signature(sig).is_ok(),
        first => matches!(first, Some(b'E' | b'R')),
    }
}

/// Everything after the first `#`, trimmed (any prefix, not only known providers).
pub(crate) fn strip_cache_prefix(raw: &[u8]) -> &[u8] {
    let sig = trim_space(raw);
    match sig.iter().position(|b| *b == b'#') {
        Some(i) => trim_space(&sig[i + 1..]),
        None => sig,
    }
}

/// Go `%q` of `string(sig[0])`: the first byte converted as a rune (U+0000..U+00FF).
pub(crate) fn first_char(sig: &[u8]) -> String {
    quote(char::from(sig[0]).to_string())
}

fn check_len(sig: &[u8]) -> Result<(), Error> {
    if sig.is_empty() {
        return err("empty signature");
    }
    if sig.len() > MAX_CLAUDE_THINKING_SIGNATURE_LEN {
        return err(format!(
            "signature exceeds maximum length ({MAX_CLAUDE_THINKING_SIGNATURE_LEN} bytes)"
        ));
    }
    Ok(())
}

/// `NormalizeClaudeThinkingSignature`: the double-layer `R` form, or a valid `Q` envelope
/// unchanged (always fully inspected, whatever `opt` says).
pub fn normalize_claude_thinking_signature(raw: impl AsRef<[u8]>, opt: ClaudeValidation) -> Result<String, Error> {
    let sig = strip_cache_prefix(raw.as_ref());
    check_len(sig)?;
    match sig[0] {
        b'Q' => {
            inspect_antigravity_claude_caqs_signature(sig)?;
            Ok(ascii(sig))
        }
        b'R' => {
            validate_double_layer(sig, opt)?;
            Ok(ascii(sig))
        }
        b'E' => {
            validate_single_layer_content(sig, opt)?;
            Ok(wire::std_encode(sig))
        }
        _ => err(format!(
            "invalid signature: expected 'E', 'R' or 'Q' prefix, got {}",
            first_char(sig)
        )),
    }
}

/// `NormalizeClaudeProviderNativeThinkingSignature`: the single-layer `E` form.
pub fn normalize_claude_provider_native_thinking_signature(
    raw: impl AsRef<[u8]>,
    opt: ClaudeValidation,
) -> Result<String, Error> {
    let sig = strip_cache_prefix(raw.as_ref());
    check_len(sig)?;
    match sig[0] {
        b'E' => {
            validate_single_layer_content(sig, opt)?;
            Ok(ascii(sig))
        }
        b'R' => {
            validate_double_layer(sig, opt)?;
            let decoded = STD
                .decode(sig)
                .map_err(|e| Error(format!("invalid double-layer signature: base64 decode failed: {e}")))?;
            Ok(ascii(&decoded))
        }
        _ => err(format!(
            "invalid signature: expected 'E' or 'R' prefix, got {}",
            first_char(sig)
        )),
    }
}

/// Decodes the outer layer of an `R` signature into its inner `E` text.
fn double_layer_inner(sig: &[u8]) -> Result<Vec<u8>, Error> {
    let decoded = STD
        .decode(sig)
        .map_err(|e| Error(format!("invalid double-layer signature: base64 decode failed: {e}")))?;
    match decoded.first() {
        None => err("invalid double-layer signature: empty after decode"),
        Some(&b'E') => Ok(decoded),
        Some(b) => err(format!(
            "invalid double-layer signature: inner does not start with 'E', got 0x{b:02x}"
        )),
    }
}

fn validate_double_layer(sig: &[u8], opt: ClaudeValidation) -> Result<(), Error> {
    let inner = double_layer_inner(sig)?;
    validate_single_layer_content(&inner, opt)
}

fn validate_single_layer_content(sig: &[u8], opt: ClaudeValidation) -> Result<(), Error> {
    let decoded = STD
        .decode(sig)
        .map_err(|e| Error(format!("invalid single-layer signature: base64 decode failed: {e}")))?;
    match decoded.first() {
        None => return err("invalid single-layer signature: empty after decode"),
        Some(&0x12) => {}
        Some(b) => {
            return err(format!(
                "invalid Claude signature: expected first byte 0x12, got 0x{b:02x}"
            ));
        }
    }
    if !opt.strict {
        return Ok(());
    }
    validate_claude_signature_payload(&decoded)
}

pub(super) fn validate_claude_signature_payload(payload: &[u8]) -> Result<(), Error> {
    match payload.first() {
        None => return err("invalid Claude signature: empty payload"),
        Some(&0x12) => {}
        Some(b) => {
            return err(format!(
                "invalid Claude signature: expected first byte 0x12, got 0x{b:02x}"
            ));
        }
    }
    let container = extract_bytes_field(payload, 2, "top-level protobuf")?;
    let channel = extract_bytes_field(container, 1, "Claude Field 2 container")?;
    validate_channel_block(channel)
}

fn validate_channel_block(channel: &[u8]) -> Result<(), Error> {
    let mut have_channel = false;
    walk_fields(channel, |num, typ, raw| {
        match num {
            1 => {
                if typ != VARINT {
                    return err("invalid Claude signature: Field 2.1.1 channel_id must be varint");
                }
                varint_field(raw, "Field 2.1.1 channel_id")?;
                have_channel = true;
            }
            2 => {
                if typ != VARINT {
                    return err("invalid Claude signature: Field 2.1.2 field2 must be varint");
                }
                varint_field(raw, "Field 2.1.2 field2")?;
            }
            6 => {
                if typ != BYTES {
                    return err("invalid Claude signature: Field 2.1.6 model_text must be bytes");
                }
                let bytes = bytes_field(raw, "Field 2.1.6 model_text")?;
                if std::str::from_utf8(bytes).is_err() {
                    return err("invalid Claude signature: Field 2.1.6 model_text is not valid UTF-8");
                }
            }
            7 => {
                if typ != VARINT {
                    return err("invalid Claude signature: Field 2.1.7 must be varint");
                }
                varint_field(raw, "Field 2.1.7")?;
            }
            _ => {}
        }
        Ok(())
    })?;
    if !have_channel {
        return err("invalid Claude signature: missing Field 2.1.1 channel_id");
    }
    Ok(())
}

fn extract_bytes_field<'a>(msg: &'a [u8], field: i64, scope: &str) -> Result<&'a [u8], Error> {
    let mut value = None;
    walk_fields(msg, |num, typ, raw| {
        if num != field {
            return Ok(());
        }
        if typ != BYTES {
            return err(format!("invalid Claude signature: {scope} field {field} must be bytes"));
        }
        value = Some(bytes_field(raw, &format!("{scope} field {field}"))?);
        Ok(())
    })?;
    value.ok_or_else(|| Error(format!("invalid Claude signature: missing {scope} field {field}")))
}

/// `walkClaudeProtobufFields`: visits every field with its raw value bytes.
pub(crate) fn walk_fields<'a>(
    msg: &'a [u8],
    mut visit: impl FnMut(i64, u8, &'a [u8]) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut offset = 0;
    while offset < msg.len() {
        let ((num, typ), n) = wire::consume_tag(&msg[offset..]).map_err(|e| {
            Error(format!(
                "invalid Claude signature: malformed protobuf tag: {}",
                e.text()
            ))
        })?;
        offset += n;
        let len = wire::consume_field_value(num, typ, &msg[offset..]).map_err(|e| {
            Error(format!(
                "invalid Claude signature: malformed protobuf field {num}: {}",
                e.text()
            ))
        })?;
        visit(num, typ, &msg[offset..offset + len])?;
        offset += len;
    }
    Ok(())
}

fn decode_failure(label: &str, e: WireError) -> Error {
    Error(format!(
        "invalid Claude signature: failed to decode {label}: {}",
        e.text()
    ))
}

fn varint_field(raw: &[u8], label: &str) -> Result<u64, Error> {
    wire::consume_varint(raw)
        .map(|(v, _)| v)
        .map_err(|e| decode_failure(label, e))
}

fn bytes_field<'a>(raw: &'a [u8], label: &str) -> Result<&'a [u8], Error> {
    wire::consume_bytes(raw)
        .map(|(v, _)| v)
        .map_err(|e| decode_failure(label, e))
}

pub(crate) fn is_canonical_uuid(s: &[u8]) -> bool {
    s.len() == 36
        && s.iter().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => *b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

/// `StripInvalidClaudeThinkingBlocks`: drops thinking blocks whose signature fails `opt`.
pub fn strip_invalid_claude_thinking_blocks(payload: &[u8], opt: ClaudeValidation) -> Vec<u8> {
    let messages = json::get(payload, "messages");
    if !messages.is_array() {
        return payload.to_vec();
    }
    let mut kept_messages = Vec::new();
    let mut modified = false;
    for message in messages.array() {
        let content = message.get("content");
        if !content.is_array() {
            kept_messages.push(message.raw().to_vec());
            continue;
        }
        let mut kept_parts = Vec::new();
        let mut stripped = false;
        for part in content.array() {
            if &*part.get("type").bytes() == b"thinking"
                && !is_valid_claude_thinking_signature(&*part.get("signature").bytes(), opt)
            {
                stripped = true;
                continue;
            }
            kept_parts.push(part.raw().to_vec());
        }
        if stripped {
            modified = true;
            let mut updated = message.raw().to_vec();
            json::set_raw(&mut updated, "content", json::join(&kept_parts));
            kept_messages.push(updated);
        } else {
            kept_messages.push(message.raw().to_vec());
        }
    }
    if !modified {
        return payload.to_vec();
    }
    let mut out = payload.to_vec();
    json::set_raw(&mut out, "messages", json::join(&kept_messages));
    out
}
