//! The CAIS and CAQS signature forms.

use super::*;

/// `ClaudeCAISSignatureInfo`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaudeCaisInfo {
    pub first_byte: u8,
    pub envelope_version: u64,
    pub channel_id: u64,
    pub model_text: String,
    pub block_kind: String,
    pub context_id: String,
    pub signature_len: usize,
    /// Channel field 2, when present.
    pub infrastructure: Option<u64>,
    /// The signature bytes came from container field 5 (version 4 and later).
    pub signature_in_container: bool,
}

/// `IsValidClaudeCAISSignature`.
pub fn is_valid_claude_cais_signature(raw: impl AsRef<[u8]>) -> bool {
    inspect_claude_cais_signature(raw).is_ok()
}

/// `InspectClaudeCAISSignature`.
pub fn inspect_claude_cais_signature(raw: impl AsRef<[u8]>) -> Result<ClaudeCaisInfo, Error> {
    let sig = strip_cache_prefix(raw.as_ref());
    check_len(sig)?;
    if sig[0] != b'C' {
        return err(format!(
            "invalid Claude CAIS signature: expected 'C' prefix, got {}",
            first_char(sig)
        ));
    }
    let decoded = STD
        .decode(sig)
        .map_err(|e| Error(format!("invalid Claude CAIS signature: base64 decode failed: {e}")))?;
    inspect_cais_payload(&decoded, false)
}

/// `InspectAntigravityClaudeCAQSSignature`: Antigravity Claude 5.5's double-base64 CAQS
/// envelope, version 4 on the Google thinking channel (18, infrastructure 2) with its
/// signature in the container. Structure only: it says nothing about cryptographic
/// validity or replay across accounts.
pub fn inspect_antigravity_claude_caqs_signature(raw: impl AsRef<[u8]>) -> Result<ClaudeCaisInfo, Error> {
    let sig = strip_cache_prefix(raw.as_ref());
    if sig.is_empty() || sig.len() > MAX_CLAUDE_THINKING_SIGNATURE_LEN {
        return err("invalid Antigravity CAQS signature length");
    }
    if sig[0] != b'Q' || sig.iter().any(|b| matches!(b, b'\r' | b'\n')) {
        return err("invalid Antigravity CAQS wrapper");
    }
    let inner = STD_STRICT
        .decode(sig)
        .map_err(|e| Error(format!("invalid Antigravity CAQS encoding: {e}")))?;
    if inner.first() != Some(&b'C') || inner.iter().any(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b'#')) {
        return err("invalid Antigravity CAQS inner encoding");
    }
    let decoded = STD_STRICT
        .decode(&inner)
        .map_err(|e| Error(format!("invalid Antigravity CAQS inner encoding: {e}")))?;
    let info =
        inspect_cais_payload(&decoded, true).map_err(|e| Error(format!("invalid Antigravity CAQS payload: {e}")))?;
    if info.envelope_version != 4
        || info.channel_id != 18
        || info.infrastructure != Some(2)
        || info.block_kind != "thinking"
        || !info.signature_in_container
    {
        return err("unsupported Antigravity CAQS envelope or channel schema");
    }
    Ok(info)
}

/// `inspectClaudeCAISPayload`: a decoded CAIS/CAQS envelope. `reject_duplicates` (the
/// Antigravity `Q` gate only) refuses a second container or channel block.
fn inspect_cais_payload(decoded: &[u8], reject_duplicates: bool) -> Result<ClaudeCaisInfo, Error> {
    match decoded.first() {
        None => return err("invalid Claude CAIS signature: empty after decode"),
        Some(&0x08) => {}
        Some(b) => {
            return err(format!(
                "invalid Claude CAIS signature: expected first byte 0x08, got 0x{b:02x}"
            ));
        }
    }
    let mut info = ClaudeCaisInfo {
        first_byte: decoded[0],
        ..Default::default()
    };
    let mut container = None;
    walk_fields(decoded, |num, typ, raw| {
        match num {
            1 => info.envelope_version = cais_varint(raw, typ, "CAIS top-level field 1 envelope version")?,
            2 => {
                if reject_duplicates && container.is_some() {
                    return err("invalid Antigravity CAQS signature: duplicate container");
                }
                container = Some(cais_bytes(raw, typ, "CAIS top-level field 2 container")?);
            }
            3 => {
                cais_varint(raw, typ, "CAIS top-level field 3 trailer")?;
            }
            _ => {}
        }
        Ok(())
    })?;
    let container =
        container.ok_or_else(|| Error("invalid Claude CAIS signature: missing top-level field 2 container".into()))?;
    let mut channel = None;
    let mut container_signature: &[u8] = &[];
    walk_fields(container, |num, typ, raw| {
        match num {
            1 => {
                if reject_duplicates && channel.is_some() {
                    return err("invalid Antigravity CAQS signature: duplicate channel block");
                }
                channel = Some(cais_bytes(raw, typ, "CAIS container field 1 channel block")?);
            }
            5 => container_signature = cais_bytes(raw, typ, "CAIS container field 5 signature bytes")?,
            _ => {}
        }
        Ok(())
    })?;
    let channel = channel
        .ok_or_else(|| Error("invalid Claude CAIS signature: missing container field 1 channel block".into()))?;
    let (mut have_channel, mut have_signature, mut have_model) = (false, false, false);
    walk_fields(channel, |num, typ, raw| {
        match num {
            1 => {
                info.channel_id = cais_varint(raw, typ, "CAIS channel field 1 channel_id")?;
                have_channel = true;
            }
            2 => info.infrastructure = Some(cais_varint(raw, typ, "CAIS channel field 2 infrastructure")?),
            3 => {
                cais_varint(raw, typ, "CAIS channel field 3 version")?;
            }
            5 => {
                let value = cais_bytes(raw, typ, "CAIS channel field 5 signature bytes")?;
                if value.is_empty() {
                    return err("invalid Claude CAIS signature: channel field 5 signature bytes must not be empty");
                }
                info.signature_len = value.len();
                have_signature = true;
            }
            6 => {
                let value = cais_utf8(raw, typ, "CAIS channel field 6 model_text")?;
                if !value.starts_with("claude-") {
                    return err(format!(
                        "invalid Claude CAIS signature: channel field 6 model_text must start with \"claude-\", got {}",
                        quote(value)
                    ));
                }
                info.model_text = value.to_owned();
                have_model = true;
            }
            7 => {
                cais_varint(raw, typ, "CAIS channel field 7")?;
            }
            8 => info.block_kind = cais_utf8(raw, typ, "CAIS channel field 8 block kind")?.to_owned(),
            11 => {
                let value = cais_utf8(raw, typ, "CAIS channel field 11 context id")?;
                if !is_canonical_uuid(value.as_bytes()) {
                    return err(format!(
                        "invalid Claude CAIS signature: channel field 11 context id must be a canonical UUID, got {}",
                        quote(value)
                    ));
                }
                info.context_id = value.to_owned();
            }
            _ => {}
        }
        Ok(())
    })?;
    if !have_signature && info.envelope_version >= 4 && !container_signature.is_empty() {
        info.signature_len = container_signature.len();
        info.signature_in_container = true;
        have_signature = true;
    }
    if !have_channel {
        return err("invalid Claude CAIS signature: missing channel field 1 channel_id");
    }
    if !have_signature {
        return err("invalid Claude CAIS signature: missing signature bytes");
    }
    if !have_model && info.envelope_version < 4 {
        return err("invalid Claude CAIS signature: missing channel field 6 model_text");
    }
    if info.envelope_version >= 4 && info.block_kind != "thinking" && info.block_kind != "narration" {
        return err(format!(
            "invalid Claude CAQS signature: expected block kind \"thinking\" or \"narration\", got {}",
            quote(&info.block_kind)
        ));
    }
    Ok(info)
}

fn cais_varint(raw: &[u8], typ: u8, label: &str) -> Result<u64, Error> {
    if typ != VARINT {
        return err(format!("invalid Claude CAIS signature: {label} must be varint"));
    }
    varint_field(raw, label)
}

fn cais_bytes<'a>(raw: &'a [u8], typ: u8, label: &str) -> Result<&'a [u8], Error> {
    if typ != BYTES {
        return err(format!("invalid Claude CAIS signature: {label} must be bytes"));
    }
    bytes_field(raw, label)
}

fn cais_utf8<'a>(raw: &'a [u8], typ: u8, label: &str) -> Result<&'a str, Error> {
    let value = cais_bytes(raw, typ, label)?;
    std::str::from_utf8(value).map_err(|_| Error(format!("invalid Claude CAIS signature: {label} must be valid UTF-8")))
}
