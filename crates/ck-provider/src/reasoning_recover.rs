//! Retrying a request that the upstream cannot read because of its reasoning history.

use crate::json as gj;
use crate::types::Request;

const CODEX_CODE: &str = "invalid_encrypted_content";

pub(crate) fn codex_refusal(status: u16, body: &[u8]) -> bool {
    status == 400
        && ["error.code", "code"]
            .iter()
            .any(|path| gj::get(body, path).str() == CODEX_CODE)
}

pub(crate) fn xai_refusal(status: u16, body: &[u8]) -> bool {
    status == 400
        && gj::get(body, "code").str() == "invalid-argument"
        && gj::get(body, "error").str()
            == "Could not decrypt the provided encrypted_content. Ensure the value is the unmodified encrypted_content from a previous response."
}

/// Resend only a private refusal, while the same credential is still admitted.
pub(crate) fn resend(body: &[u8], request: &Request<'_>) -> Option<Vec<u8>> {
    without_reasoning(body).filter(|_| request.can_resend())
}

pub(crate) fn has_reasoning(body: &[u8]) -> bool {
    let input = gj::get(body, "input");
    let mut found = false;
    if input.is_array() {
        input.each(|_, item| {
            found = item.get("type").str() == "reasoning";
            !found
        });
    }
    found
}

/// Prepare a single resend from the actual upload, without going through shaping or replay again.
/// Delete only the rejected items and surplus commas, keeping even the surrounding whitespace.
fn without_reasoning(body: &[u8]) -> Option<Vec<u8>> {
    let input = gj::get(body, "input");
    if !input.is_array() {
        return None;
    }
    let items: Vec<_> = input
        .array()
        .into_iter()
        .map(|item| (item.index, item.raw().len(), item.get("type").bytes()))
        .collect();
    if items.iter().any(|(_, _, kind)| kind.as_ref() == b"compaction")
        || !items.iter().any(|(_, _, kind)| kind.as_ref() == b"reasoning")
    {
        return None;
    }
    let mut out = Vec::with_capacity(body.len());
    let mut gap = input.index + 1;
    out.extend_from_slice(&body[..gap]);
    let mut kept = false;
    for (start, len, kind) in items {
        let keep = kind.as_ref() != b"reasoning";
        let separator = &body[gap..start];
        if keep && kept {
            out.extend_from_slice(separator);
        } else {
            out.extend(separator.iter().filter(|&&byte| byte != b','));
        }
        if keep {
            out.extend_from_slice(&body[start..start + len]);
            kept = true;
        }
        gap = start + len;
    }
    out.extend_from_slice(&body[gap..]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasoning_recover_preserves_upload_bytes() {
        let upload = br#"{ "input" : [ {"type":"reasoning"}, { "n": 3.0 },{"type":"reasoning"},{"type":"reasoning"}, { "s": "\u0041" }, {"type":"reasoning"} ], "meta": [ 1 ] }"#;
        let stripped = br#"{ "input" : [  { "n": 3.0 }, { "s": "\u0041" }  ], "meta": [ 1 ] }"#;
        assert_eq!(without_reasoning(upload).as_deref(), Some(stripped.as_slice()));
        assert_eq!(
            without_reasoning(br#"{"input":[{"type":"reasoning"}]}"#).as_deref(),
            Some(br#"{"input":[]}"#.as_slice())
        );
        assert!(without_reasoning(br#"{"input":[{"type":"reasoning"},{"type":"compaction"}]}"#).is_none());
        assert!(without_reasoning(br#"{"input":[{"type":"message"}]}"#).is_none());
    }
}
