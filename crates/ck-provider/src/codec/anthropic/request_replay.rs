//! Replay signatures of thinking blocks bound for an Anthropic upstream.
use super::At;
use crate::boundary::is;
use crate::codec::document::Value;
use crate::codec::{Error, Result, document::Document};

/// Whether some replay entry has no binding: an imported document, whose entries are matched
/// by position instead.
pub(super) fn unbound(doc: &Document, x: usize) -> Result<bool> {
    match doc.member(x, "replay")? {
        Some(replay) => doc
            .children(replay)?
            .try_fold(false, |any, entry| Ok::<_, Error>(any || doc.origin(entry)?.is_none())),
        None => Ok(false),
    }
}

/// The replay signature of a reasoning part: its bound entry's, or for an imported document,
/// which carries no bindings, the entry's at the part's position.
pub(super) fn signature(doc: &Document, part: usize, at: At, block_index: u64) -> Result<Option<usize>> {
    let Some(replay) = doc.member(doc.required(doc.root(), "x_ck")?, "replay")? else {
        return Ok(None);
    };
    for entry in doc.origins(part)? {
        if doc.node(entry)?.parent == Some(replay)
            && is(doc, entry, "kind", "anthropic")?
            && let Some(signature) = doc.member(entry, "signature")?
        {
            return Ok(Some(signature));
        }
    }
    if at.unbound_replay {
        for entry in doc.children(replay)? {
            if doc.origin(entry)?.is_none()
                && is(doc, entry, "kind", "anthropic")?
                && doc.unsigned(doc.required(entry, "message_index")?)? == at.message
                && doc.unsigned(doc.required(entry, "block_index")?)? == block_index
                && let Some(signature) = doc.member(entry, "signature")?
            {
                return Ok(Some(signature));
            }
        }
    }
    Ok(None)
}

/// Only Anthropic can authenticate its own thinking. Never turn a foreign
/// signature or encrypted reasoning into a Messages history block.
pub(super) fn omit(doc: &Document, part: usize, at: At, block_index: u64) -> Result<bool> {
    // The only accepted opaque Responses item is `additional_tools`, written with the declarations.
    if is(doc, part, "type", "opaque")? && is(doc, part, "protocol", "responses")? {
        return Ok(true);
    }
    if is(doc, part, "type", "reasoning_summary")? || is(doc, part, "type", "encrypted")? {
        return Ok(true);
    }
    if !is(doc, part, "type", "reasoning")? {
        return Ok(false);
    }
    match signature(doc, part, at, block_index)? {
        Some(signature) => doc.string_is(signature, ""),
        None => Ok(true),
    }
}

/// Responses can carry a separate reasoning item with only an empty summary.
pub(super) fn empty_assistant(doc: &Document, message: usize, at: At) -> Result<bool> {
    if !is(doc, message, "role", "assistant")? || doc.member(message, "tool_calls")?.is_some() {
        return Ok(false);
    }
    let Some(content) = doc.member(message, "content")? else {
        return Ok(false);
    };
    if !matches!(doc.node(content)?.value, Value::Array) {
        return Ok(false);
    }
    for (index, part) in doc.children(content)?.enumerate() {
        if !omit(doc, part, at, index as u64)? {
            return Ok(false);
        }
    }
    Ok(doc.node(content)?.first.is_some()
        || is(doc, doc.required(doc.root(), "x_ck")?, "original_protocol", "responses")?)
}
