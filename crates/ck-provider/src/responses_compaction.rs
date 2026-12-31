//! Responses compaction for the Gemini API and Antigravity routes: a summary turn sealed into
//! an opaque `compaction` item, and expanded again when a later request carries it.
//!
//! Capsules are AES-256-GCM under a key derived from a fixed secret, so either route and any
//! CLIProxyAPI instance can open them: `cpa-ag-compact-v1:`, then unpadded URL-safe base64 of
//! nonce, ciphertext and tag.

use crate::json as gj;
use btls::symm::{Cipher, decrypt_aead, encrypt_aead};
use sha2::{Digest, Sha256};

const PREFIX: &str = "cpa-ag-compact-v1:";
const KEY_SECRET: &[u8] = b"CLIProxyAPI";
const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;
pub(crate) const SUMMARY_PROMPT: &str = "Please provide a concise and comprehensive summary of the preceding conversation and task progress so far, including user goals, key findings, actions taken, and current status, so that work can continue smoothly.";

fn has_input_type(payload: &[u8], kind: &[u8]) -> bool {
    let input = gj::get(payload, "input");
    input.is_array() && input.array().iter().any(|item| *item.get("type").bytes() == *kind)
}

/// `HasResponsesCompactionTrigger`.
pub(crate) fn has_trigger(payload: &[u8]) -> bool {
    has_input_type(payload, b"compaction_trigger")
}

/// `HasResponsesCompactionItem`.
pub(crate) fn has_item(payload: &[u8]) -> bool {
    has_input_type(payload, b"compaction")
}

/// The `fmt.Errorf` of a failed summary extraction or seal: no status and not a
/// transport fault, so the scheduler classifies it like any statusless model failure.
pub(crate) fn statusless(message: impl Into<String>) -> crate::exec::ExecError {
    crate::exec::ExecError::local(0, crate::exec::FailureScope::Model, message)
}

/// Prepares a summary turn without carrying over the client's tool or output controls.
pub(crate) fn summary_payload(payload: &[u8]) -> Vec<u8> {
    let mut out = payload.to_vec();
    let input = gj::get(payload, "input");
    let mut prompt = br#"{"type":"message","role":"user","content":[{"type":"input_text"}]}"#.to_vec();
    gj::set_str(&mut prompt, "content.0.text", SUMMARY_PROMPT);
    let items: Vec<Vec<u8>> = if input.is_array() {
        let mut items: Vec<Vec<u8>> = input
            .array()
            .iter()
            .filter(|item| *item.get("type").bytes() != *b"compaction_trigger")
            .map(|item| item.raw().to_vec())
            .collect();
        items.push(prompt);
        items
    } else if input.kind == gj::Kind::String && !input.bytes().is_empty() {
        let mut message = br#"{"type":"message","role":"user","content":[{"type":"input_text"}]}"#.to_vec();
        gj::set_str(&mut message, "content.0.text", input.bytes());
        vec![message, prompt]
    } else {
        vec![prompt]
    };
    gj::set_raw(&mut out, "input", gj::join(&items));
    for field in [
        "stream",
        "tools",
        "tool_choice",
        "previous_response_id",
        "parallel_tool_calls",
        "additional_tools",
        "truncation",
        "metadata",
        // The caller's answer format is not the summary's.
        "text.format",
    ] {
        gj::delete(&mut out, field);
    }
    gj::set_bool(&mut out, "stream", false);
    out
}

fn key() -> [u8; 32] {
    Sha256::digest(KEY_SECRET).into()
}

/// Seals the summary in the format both routes replay.
pub(crate) fn seal(summary: &str, model: &str) -> Result<String, String> {
    let mut plaintext = b"{\"summary\":".to_vec();
    gj::marshal_str(&mut plaintext, summary.as_bytes(), true);
    plaintext.extend_from_slice(b",\"model\":");
    gj::marshal_str(&mut plaintext, model.as_bytes(), true);
    plaintext.extend_from_slice(format!(",\"created_at\":{}}}", chrono::Utc::now().timestamp()).as_bytes());
    let mut nonce = [0u8; NONCE_LEN];
    getrandom::fill(&mut nonce).map_err(|e| format!("generate nonce: {e}"))?;
    let mut tag = [0u8; TAG_LEN];
    let ciphertext = encrypt_aead(Cipher::aes_256_gcm(), &key(), Some(&nonce), &[], &plaintext, &mut tag)
        .map_err(|e| format!("create gcm: {e}"))?;
    let sealed = [&nonce[..], &ciphertext, &tag].concat();
    use base64::Engine;
    Ok(format!(
        "{PREFIX}{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sealed)
    ))
}

/// `UnsealAntigravityCompaction`, with Go's error text.
pub(crate) fn unseal(capsule: &str) -> Result<String, String> {
    let Some(raw) = capsule.strip_prefix(PREFIX) else {
        return Err("unrecognized compaction capsule format".into());
    };
    let sealed = crate::signature::raw_url_base64_decode(raw.as_bytes())
        .map_err(|e| format!("decode compaction capsule: {e}"))?;
    if sealed.len() < NONCE_LEN + TAG_LEN {
        return Err("compaction capsule ciphertext too short".into());
    }
    let (nonce, rest) = sealed.split_at(NONCE_LEN);
    let (ciphertext, tag) = rest.split_at(rest.len() - TAG_LEN);
    let plaintext = decrypt_aead(Cipher::aes_256_gcm(), &key(), Some(nonce), &[], ciphertext, tag)
        .map_err(|_| "invalid or corrupted compaction capsule: cipher: message authentication failed".to_owned())?;
    // ponytail: json.Unmarshal's error text for a forged capsule (one that decrypts but
    // is not the capsule JSON) is not reproduced; Go and Rust capsules always parse.
    if !gj::std_valid(&plaintext) || !gj::parse(&plaintext).is_object() {
        return Err("unmarshal compaction capsule: invalid capsule data".into());
    }
    Ok(gj::get(&plaintext, "summary").str().into_owned())
}

/// `ExpandAntigravityCompactionCapsules`: each compaction item becomes a developer
/// message carrying its summary.
pub(crate) fn expand(payload: &[u8]) -> Result<Vec<u8>, String> {
    let input = gj::get(payload, "input");
    if !input.is_array() {
        return Ok(payload.to_vec());
    }
    let mut changed = false;
    let mut items = Vec::new();
    for item in input.array() {
        if *item.get("type").bytes() != *b"compaction" {
            items.push(item.raw().to_vec());
            continue;
        }
        let summary =
            unseal(&item.get("encrypted_content").str()).map_err(|e| format!("invalid compaction capsule: {e}"))?;
        let mut message = br#"{"type":"message","role":"developer","content":[{"type":"input_text"}]}"#.to_vec();
        gj::set_str(&mut message, "content.0.text", replay_text(&summary));
        items.push(message);
        changed = true;
    }
    if !changed {
        return Ok(payload.to_vec());
    }
    gj::try_set_raw(payload, "input", gj::join(&items))
}

/// A summary re-enters history as an instruction, not as a new user turn.
pub(crate) fn replay_text(summary: &str) -> String {
    format!("Context summary from previous turns:\n{summary}")
}

/// Text from the Responses summary turn.
pub(crate) fn summary_text(response: &[u8]) -> Result<String, String> {
    let output = gj::get(response, "output");
    if output.is_array() {
        let mut texts = Vec::new();
        for item in output.array() {
            if *item.get("type").bytes() != *b"message" {
                continue;
            }
            let content = item.get("content");
            if content.is_array() {
                for part in content.array() {
                    let text = part.get("text").str().into_owned();
                    let kind = part.get("type").bytes();
                    if (*kind == *b"output_text" || *kind == *b"text") && !text.is_empty() {
                        texts.push(text);
                    }
                }
            } else if content.kind == gj::Kind::String && !content.bytes().is_empty() {
                texts.push(content.str().into_owned());
            }
        }
        if !texts.is_empty() {
            return Ok(texts.join("\n"));
        }
    }
    Err("no summary text found in upstream response".into())
}

/// Token counts from the Responses summary turn.
pub(crate) fn summary_usage(response: &[u8]) -> (i64, i64, i64) {
    let field = |path: &str| gj::get(response, path).int();
    (
        field("usage.input_tokens"),
        field("usage.output_tokens"),
        field("usage.total_tokens"),
    )
}

fn nano_id(prefix: &str) -> String {
    format!(
        "{prefix}{}",
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
    )
}

fn item(status: &str, id: &str, capsule: &str) -> Vec<u8> {
    let mut item = format!(r#"{{"type":"compaction","status":"{status}"}}"#).into_bytes();
    gj::set_str(&mut item, "id", id);
    gj::set_str(&mut item, "encrypted_content", capsule);
    item
}

fn usage(input: i64, output: i64, total: i64) -> Vec<u8> {
    let mut usage =
        br#"{"input_tokens_details":{"cached_tokens":0},"output_tokens_details":{"reasoning_tokens":0}}"#.to_vec();
    gj::set_int(&mut usage, "input_tokens", input);
    gj::set_int(&mut usage, "output_tokens", output);
    gj::set_int(&mut usage, "total_tokens", total);
    usage
}

/// A buffered Responses result containing one compaction item.
pub(crate) fn response(model: &str, capsule: &str, counts: Option<(i64, i64, i64)>) -> Vec<u8> {
    let now = chrono::Utc::now().timestamp();
    let response_id = nano_id("resp_ag_compact_");
    let item = item("completed", &nano_id("cmp_ag_compact_"), capsule);
    let mut out = br#"{"object":"response.compaction","status":"completed"}"#.to_vec();
    gj::set_str(&mut out, "id", response_id);
    gj::set_int(&mut out, "created_at", now);
    gj::set_str(&mut out, "model", model);
    gj::set_raw(&mut out, "output", gj::join(&[item]));
    if let Some((input, output, total)) = counts {
        gj::set_raw(&mut out, "usage", usage(input, output, total));
    }
    out
}

fn frame(event: &str, data: &[u8]) -> Vec<u8> {
    [b"event: ", event.as_bytes(), b"\ndata: ", data, b"\n\n"].concat()
}

/// The five Responses events of one compaction item.
pub(crate) fn stream_chunks(model: &str, capsule: &str, counts: Option<(i64, i64, i64)>) -> Vec<Vec<u8>> {
    let now = chrono::Utc::now().timestamp();
    let response_id = nano_id("resp_ag_compact_");
    let item_id = nano_id("cmp_ag_compact_");
    let in_progress = item("in_progress", &item_id, capsule);
    let completed = item("completed", &item_id, capsule);

    let mut created =
        br#"{"object":"response","status":"in_progress","background":false,"error":null,"output":[]}"#.to_vec();
    gj::set_str(&mut created, "id", &response_id);
    gj::set_int(&mut created, "created_at", now);
    gj::set_str(&mut created, "model", model);

    let mut done = br#"{"object":"response","status":"completed","background":false,"error":null}"#.to_vec();
    gj::set_str(&mut done, "id", &response_id);
    gj::set_int(&mut done, "created_at", now);
    gj::set_int(&mut done, "completed_at", now);
    gj::set_str(&mut done, "model", model);
    gj::set_raw(&mut done, "output", gj::join(&[&completed]));
    if let Some((input, output, total)) = counts {
        gj::set_raw(&mut done, "usage", usage(input, output, total));
    }

    let event = |template: &[u8], key: &str, value: &[u8]| {
        let mut out = template.to_vec();
        gj::set_raw(&mut out, key, value);
        out
    };
    vec![
        frame(
            "response.created",
            &event(
                br#"{"type":"response.created","sequence_number":0}"#,
                "response",
                &created,
            ),
        ),
        frame(
            "response.in_progress",
            &event(
                br#"{"type":"response.in_progress","sequence_number":1}"#,
                "response",
                &created,
            ),
        ),
        frame(
            "response.output_item.added",
            &event(
                br#"{"type":"response.output_item.added","sequence_number":2,"output_index":0}"#,
                "item",
                &in_progress,
            ),
        ),
        frame(
            "response.output_item.done",
            &event(
                br#"{"type":"response.output_item.done","sequence_number":3,"output_index":0}"#,
                "item",
                &completed,
            ),
        ),
        frame(
            "response.completed",
            &event(
                br#"{"type":"response.completed","sequence_number":4}"#,
                "response",
                &done,
            ),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_usage_keeps_output_only_counts() {
        assert_eq!(summary_usage(br#"{"usage":{"output_tokens":7}}"#), (0, 7, 0));
        assert_eq!(
            summary_usage(br#"{"usage":{"input_tokens":0,"output_tokens":7,"total_tokens":0}}"#),
            (0, 7, 0)
        );
    }

    #[test]
    fn capsules_round_trip_and_reject_tampering() {
        let capsule = seal("plan <a> & \"b\"", "gemini-3-flash").unwrap();
        assert!(capsule.starts_with(PREFIX));
        assert_eq!(unseal(&capsule).unwrap(), "plan <a> & \"b\"");
        // A character inside the ciphertext: the last one may carry only padding bits,
        // which the decoder ignores.
        let mut tampered = capsule.clone().into_bytes();
        let middle = PREFIX.len() + (tampered.len() - PREFIX.len()) / 2;
        tampered[middle] = if tampered[middle] == b'A' { b'B' } else { b'A' };
        assert_eq!(
            unseal(std::str::from_utf8(&tampered).unwrap()).unwrap_err(),
            "invalid or corrupted compaction capsule: cipher: message authentication failed"
        );
        assert_eq!(unseal("x").unwrap_err(), "unrecognized compaction capsule format");
        assert_eq!(
            unseal("cpa-ag-compact-v1:AA=A").unwrap_err(),
            "decode compaction capsule: illegal base64 data at input byte 2"
        );
    }
}
