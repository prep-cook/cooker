//! Restore signed thinking and the search blocks its signatures cover.
use super::{At, ClientTools, Encoder, RequestView, part_value, turns};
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
    // Declarations are written separately. Search findings are already in the answer text.
    if is(doc, part, "type", "opaque")? && is(doc, part, "protocol", "responses")? {
        return Ok(true);
    }
    if is(doc, part, "type", "reasoning_summary")? || is(doc, part, "type", "encrypted")? {
        return Ok(true);
    }
    // A signature covers everything before its block, so the thinking after a search is refused
    // without that search.
    if at.searched && (is(doc, part, "type", "reasoning")? || is(doc, part, "type", "redacted")?) {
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

/// Whether `message` holds a public search item without native blocks.
pub(super) fn search(doc: &Document, message: usize) -> Result<bool> {
    let Some(content) = doc.member(message, "content")? else {
        return Ok(false);
    };
    if !matches!(doc.node(content)?.value, Value::Array) {
        return Ok(false);
    }
    for part in doc.children(content)? {
        if is(doc, part, "type", "opaque")?
            && is(doc, part, "protocol", "responses")?
            && is(doc, doc.required(part, "value")?, "type", "web_search_call")?
        {
            return Ok(true);
        }
    }
    Ok(false)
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

/// Only a bound entry that survived producer admission can restore a search.
pub(super) fn search_blocks(doc: &Document, message: usize) -> Result<Option<usize>> {
    let replay = doc.member(doc.required(doc.root(), "x_ck")?, "replay")?;
    for entry in doc.origins(message)? {
        if replay.is_some()
            && doc.node(entry)?.parent == replay
            && is(doc, entry, "kind", "anthropic")?
            && doc.member(entry, "producer")?.is_some()
            && let Some(blocks) = doc.member(entry, "search_blocks")?
        {
            return Ok(Some(blocks));
        }
    }
    Ok(None)
}

/// Responses splits a turn around each search. Rejoin the pieces in signed order,
/// using the usual part and call encoders for everything the client can see.
pub(super) fn search_turn(
    view: RequestView<'_>,
    mut message: usize,
    mut blocks: usize,
    mut at: At,
    client: &ClientTools,
    e: &mut Encoder<'_, '_>,
) -> Result<u64> {
    let doc = view.document;
    e.bytes(br#"{"role":"assistant","content":["#)?;
    let mut first = true;
    let mut called = false;
    loop {
        let head = |name| -> Result<Option<usize>> {
            match doc.member(message, name)? {
                Some(list) => Ok(doc.node(list)?.first),
                None => Ok(None),
            }
        };
        let mut part = head("content")?;
        let mut call = head("tool_calls")?;
        called |= call.is_some();
        for (index, attrs) in doc.children(blocks)?.enumerate() {
            if !first {
                e.bytes(b",")?;
            }
            first = false;
            if is(doc, attrs, "type", "web_search_tool_result")? {
                search_result(view, attrs, e)?;
            } else if is(doc, attrs, "type", "server_tool_use")? {
                doc.write(attrs, e)?;
            } else if is(doc, attrs, "type", "tool_use")? {
                let node = call.ok_or(Error::Schema)?;
                turns::tool_call(doc, node, client, Some(attrs), e)?;
                call = doc.node(node)?.next;
            } else {
                let node = part.ok_or(Error::Schema)?;
                part_value(view, node, at, index as u64, Some(attrs), e)?;
                part = doc.node(node)?.next;
            }
        }
        let Some(next) = doc.node(message)?.next else { break };
        let Some(next_blocks) = search_blocks(doc, next)? else {
            break;
        };
        message = next;
        blocks = next_blocks;
        at.message += 1;
    }
    e.bytes(b"]}")?;
    if called {
        return turns::after_calls(view, message, at, e);
    }
    Ok(at.message + 1)
}

/// Only producer-bound search blocks carry a result encoded by the history projector.
/// Decode that JSON text directly into the request without building a tree of hits.
fn search_result(view: RequestView<'_>, attrs: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = view.document;
    let payload = doc.required(attrs, "content")?;
    e.bytes(b"{")?;
    for (index, field) in doc.children(attrs)?.enumerate() {
        if index > 0 {
            e.bytes(b",")?;
        }
        doc.write_name(doc.node(field)?.name.ok_or(Error::Schema)?, e)?;
        e.bytes(b":")?;
        if field != payload {
            doc.write(field, e)?;
        } else if let Value::String(text) = doc.node(field)?.value {
            crate::codec::json::Decoded::new(doc.source(text)?, text.span)?.text(|s| e.bytes(s.as_bytes()))?;
        } else {
            view.media.raw_bytes(doc, field, |bytes| e.bytes(bytes))?;
        }
    }
    e.bytes(b"}")
}
