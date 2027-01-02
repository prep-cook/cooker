//! Tool result parts as Responses `function_call_output` items.
use super::super::super::is;
use super::{separate, write_part};
use crate::codec::{
    Error, RequestView, Result,
    document::{Document, Value},
    encode::Encoder,
};

/// The value a Gemini function response holds and whether it reports a failure: its only
/// `result` or `error` member, else the whole `response` object; `None` for any other tool
/// result. Scheduling hints beside it are left out, media `parts` are refused.
pub(in super::super) fn outcome(doc: &Document, part: usize) -> Result<Option<(usize, bool)>> {
    let Some(native) = doc.member(part, "result")? else {
        return Ok(None);
    };
    if !matches!(doc.node(native)?.value, Value::Object) {
        return Err(Error::Schema);
    }
    if let Some(media) = doc.member(native, "parts")?
        && doc.node(media)?.first.is_some()
    {
        return Err(Error::Unsupported);
    }
    let response = doc.required(native, "response")?;
    if !matches!(doc.node(response)?.value, Value::Object) {
        return Err(Error::Schema);
    }
    let mut members = doc.children(response)?;
    if let (Some(only), None) = (members.next(), members.next()) {
        let name = doc.node(only)?.name.ok_or(Error::Schema)?;
        if doc.name_is(name, "error")? {
            return Ok(Some((only, true)));
        }
        if doc.name_is(name, "result")? {
            return Ok(Some((only, false)));
        }
    }
    Ok(Some((response, false)))
}

/// Whether array `content` has a tool result part.
pub(super) fn has_results(doc: &Document, content: usize) -> Result<bool> {
    if !matches!(doc.node(content)?.value, Value::Array) {
        return Ok(false);
    }
    for part in doc.children(content)? {
        if is(doc, part, "type", "tool_result")? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Writes each tool result part of array `content` as a `function_call_output` item ahead of the
/// turn's other items; returns whether there was one. A single text part is the output string,
/// other content a list of input parts, and a Gemini response its text or JSON text. Responses
/// has no error flag, so a failed result's text starts with `Error: `.
pub(super) fn write_results(
    view: RequestView<'_>,
    content: usize,
    first: &mut bool,
    e: &mut Encoder<'_, '_>,
) -> Result<bool> {
    let doc = view.document;
    if !matches!(doc.node(content)?.value, Value::Array) {
        return Ok(false);
    }
    let mut any = false;
    for part in doc.children(content)? {
        if !is(doc, part, "type", "tool_result")? {
            continue;
        }
        any = true;
        separate(first, e)?;
        e.bytes(b"{\"type\":\"function_call_output\",\"call_id\":")?;
        doc.write(doc.required(part, "tool_call_id")?, e)?;
        e.bytes(b",\"output\":")?;
        if let Some((value, failed)) = outcome(doc, part)? {
            write_text(doc, value, failed, e)?;
        } else {
            write_output(view, part, e)?;
        }
        e.bytes(b"}")?;
    }
    Ok(any)
}

fn write_output(view: RequestView<'_>, part: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = view.document;
    let failed = match doc.member(part, "is_error")? {
        Some(n) => matches!(doc.node(n)?.value, Value::Bool(true)),
        None => false,
    };
    let content = doc.member(part, "content")?;
    let items = || Ok::<_, Error>(content.map(|c| doc.children(c)).transpose()?.into_iter().flatten());
    let mut leading = items()?;
    match (leading.next(), leading.next()) {
        (None, _) => return e.bytes(if failed { b"\"Error\"" } else { b"\"\"" }),
        (Some(text), None)
            if is(doc, text, "type", "text")?
                && crate::codec::anthropic::content::document_group(doc, text)?.is_none() =>
        {
            return write_text(doc, doc.required(text, "text")?, failed, e);
        }
        _ => (),
    }
    e.bytes(b"[")?;
    if failed {
        e.bytes(b"{\"type\":\"input_text\",\"text\":\"Error:\"}")?;
    }
    for (i, item) in items()?.enumerate() {
        if i > 0 || failed {
            e.bytes(b",")?;
        }
        write_part(view, item, false, e)?;
    }
    e.bytes(b"]")
}

/// Writes `value` as one string: a string's own text, any other value's compact JSON.
fn write_text(doc: &Document, value: usize, failed: bool, e: &mut Encoder<'_, '_>) -> Result<()> {
    let text = matches!(
        doc.node(value)?.value,
        Value::String(_) | Value::Text(_) | Value::Fragments | Value::Utf8Media
    );
    if !text {
        return e.quoted_json(|e| {
            if failed {
                e.bytes(b"Error: ")?;
            }
            doc.write(value, e)
        });
    }
    if !failed {
        return doc.write(value, e);
    }
    e.bytes(b"\"Error: ")?;
    let mut chars = doc.chars(value)?;
    while let Some(c) = chars.next_scalar()? {
        e.escaped(c.encode_utf8(&mut [0; 4]))?;
    }
    e.bytes(b"\"")
}
