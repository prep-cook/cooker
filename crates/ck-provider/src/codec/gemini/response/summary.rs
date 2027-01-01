use ck_stream::Writer;

use super::{Document, Error, Result, State, Value, usage};
use crate::codec::{client_tools, summary::Summary};

pub(super) fn finish(summary: Summary, owner: &mut Writer, state: &mut State, doc: &Document) -> Result<()> {
    let root = doc.root();
    super::super::object(doc, root)?;
    if let Some(error) = doc.member(root, "error")? {
        return state.upstream_error(owner, doc, error);
    }
    let reported = doc.member(root, "usageMetadata")?;
    let Some(text) = text(doc)? else {
        if let Some(reported) = reported {
            state.start(owner, doc)?;
            state.usage(owner, doc, reported)?;
        }
        return Err(Error::Truncated);
    };
    let native = reported
        .map(|n| super::super::mapped(owner, |e| doc.write(n, e)))
        .transpose()?;
    summary.publish(
        owner,
        state.identity,
        &mut state.terminal,
        &text,
        move |emitter, owner| {
            if let Some(native) = native {
                usage::emit(emitter, owner, &native, true)?;
            }
            Ok(())
        },
    )
}

/// Only a complete final answer can replace the history. Thoughts alone are not that answer.
fn text(doc: &Document) -> Result<Option<String>> {
    let root = doc.root();
    if let Some(feedback) = doc.member(root, "promptFeedback")?
        && let Some(reason) = doc.member(feedback, "blockReason")?
        && !doc.string_is(reason, "BLOCK_REASON_UNSPECIFIED")?
    {
        return Ok(None);
    }
    let Some(candidates) = doc.member(root, "candidates")? else {
        return Ok(None);
    };
    super::super::array(doc, candidates)?;
    let mut text = String::new();
    for (index, candidate) in doc.children(candidates)?.enumerate() {
        if !crate::boundary::is(doc, candidate, "finishReason", "STOP")? {
            return Ok(None);
        }
        let Some(content) = doc.member(candidate, "content")? else {
            continue;
        };
        if let Some(parts) = doc.member(content, "parts")? {
            super::super::array(doc, parts)?;
            for part in doc.children(parts)? {
                if doc.member(part, "functionCall")?.is_some()
                    || doc.member(part, "executableCode")?.is_some()
                    || doc.member(part, "toolCall")?.is_some()
                {
                    return Ok(None);
                }
                let thought = doc
                    .member(part, "thought")?
                    .is_some_and(|n| matches!(doc.node(n).map(|n| n.value), Ok(Value::Bool(true))));
                if index == 0
                    && !thought
                    && let Some(value) = doc.member(part, "text")?
                {
                    text.push_str(&client_tools::text(doc, value)?);
                }
            }
        }
    }
    Ok((!text.trim().is_empty()).then_some(text))
}
