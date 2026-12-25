//! Tool calls and their results as Gemini `functionCall` and `functionResponse` parts.
use super::super::{
    member, members,
    request_foreign::{following, namespace, write_name},
    request_schema::{is_media, is_result, next_in_turn},
};
use crate::codec::{
    Error, RequestView, Result,
    client_tools::ClientTools,
    document::{Document, Value},
    encode::Encoder,
};

/// Writes `"functionCall":{...}` under the name its tool has in `tools`; a synthesized call id
/// has no native field.
pub(super) fn function_call(
    doc: &Document,
    part: usize,
    synthetic_id: bool,
    tools: &ClientTools,
    e: &mut Encoder<'_, '_>,
) -> Result<()> {
    e.bytes(b"\"functionCall\":{\"name\":")?;
    let function = doc.required(part, "function")?;
    let namespace = namespace(doc, function)?;
    write_name(doc, doc.required(function, "name")?, namespace, tools, e)?;
    if !synthetic_id {
        member(doc, part, "id", e)?;
    }
    if let Some(args) = doc.member(function, "arguments")? {
        e.bytes(b",\"args\":")?;
        if super::super::is(doc, part, "type", "custom")? {
            e.bytes(b"{\"input\":")?;
            doc.write(args, e)?;
            e.bytes(b"}")?;
        } else {
            doc.write(args, e)?;
        }
    }
    let known: &[&str] = match namespace {
        Some(_) => &["name", "arguments", "namespace"],
        None => &["name", "arguments"],
    };
    members(doc, function, known, e)?;
    e.bytes(b"}")
}
/// Writes a Gemini client's `"functionResponse":{...}`; a linked id the source omitted stays
/// omitted. Other results go through [`function_results`].
pub(super) fn function_response(
    doc: &Document,
    part: usize,
    synthetic_id: bool,
    e: &mut Encoder<'_, '_>,
) -> Result<()> {
    let result = doc.required(part, "result")?;
    e.bytes(b"\"functionResponse\":{\"name\":")?;
    doc.write(doc.required(result, "name")?, e)?;
    if !synthetic_id {
        e.bytes(b",\"id\":")?;
        doc.write(doc.required(part, "tool_call_id")?, e)?;
    }
    members(doc, result, &["name"], e)?;
    e.bytes(b"}")
}
/// Writes the tool messages or tool result parts from `first` on as `functionResponse` parts in
/// the order of the calls of model turn `run` they answer, since Gemini before 3 pairs responses
/// with calls by position. The fence matched each to exactly one call by id, so the pairing stays
/// the client's.
pub(super) fn function_results(
    view: RequestView<'_>,
    first: usize,
    run: Option<usize>,
    tools: &ClientTools,
    e: &mut Encoder<'_, '_>,
) -> Result<()> {
    let doc = view.document;
    let (mut written, mut message) = (0, run);
    while let Some(m) = message {
        // A text of the turn stands between its calls as a message without any.
        let calls = doc.member(m, "tool_calls")?.map(|c| doc.children(c)).transpose()?;
        for call in calls.into_iter().flatten() {
            let mut tool = Some(first);
            while let Some(t) = tool
                && is_result(doc, t)?
            {
                if doc.equal_strings(doc.required(t, "tool_call_id")?, doc.required(call, "id")?)? {
                    e.bytes(if written == 0 { b"{" } else { b",{" })?;
                    function_result(view, t, call, tools, e)?;
                    e.bytes(b"}")?;
                    sibling_media(view, t, e)?;
                    written += 1;
                }
                tool = following(doc, t)?;
            }
        }
        message = match run {
            Some(start) => next_in_turn(doc, start, m)?,
            None => None,
        };
    }
    // Every message of the group was written once.
    let (mut total, mut tool) = (0, Some(first));
    while let Some(t) = tool
        && is_result(doc, t)?
    {
        (total, tool) = (total + 1, following(doc, t)?);
    }
    if written != total {
        return Err(Error::Schema);
    }
    Ok(())
}
/// Gemini 3 and later take a result's images and documents in `functionResponse.parts`. Older
/// models, and names that state no generation, take them as parts beside the response.
fn takes_response_parts(doc: &Document) -> Result<bool> {
    let mut chars = doc.chars(doc.required(doc.root(), "model")?)?;
    let mut model = String::new();
    while let Some(c) = chars.next_scalar()? {
        model.push(c);
    }
    Ok(model.split_once("gemini-").is_some_and(|(_, name)| {
        let generation = name.split(|c: char| !c.is_ascii_digit()).next();
        generation.and_then(|g| g.parse::<u32>().ok()).is_some_and(|g| g >= 3)
    }))
}
/// The media blocks of a result, each with whether it goes into `functionResponse.parts`.
fn result_media(doc: &Document, message: usize) -> Result<Vec<(usize, bool)>> {
    let mut media = Vec::new();
    if let Some(content) = doc.member(message, "content")?
        && matches!(doc.node(content)?.value, Value::Array)
    {
        let nests = takes_response_parts(doc)?;
        for part in doc.children(content)? {
            if is_media(doc, part)? {
                let kind = |name| super::super::is(doc, part, "type", name);
                media.push((part, nests && (kind("image")? || kind("document")?)));
            }
        }
    }
    Ok(media)
}
/// Writes the media of a result that its response does not hold, as the parts after it.
fn sibling_media(view: RequestView<'_>, message: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    for (part, nested) in result_media(view.document, message)? {
        if !nested {
            e.bytes(b",{")?;
            super::media(view, part, e)?;
            e.bytes(b"}")?;
        }
    }
    Ok(())
}
/// Writes a Chat tool message or a canonical tool result as `"functionResponse":{...}`: the name
/// of `call`, which it answers, its id and its text as `response.result`, or `response.error`
/// when it failed.
fn function_result(
    view: RequestView<'_>,
    message: usize,
    call: usize,
    tools: &ClientTools,
    e: &mut Encoder<'_, '_>,
) -> Result<()> {
    let doc = view.document;
    let id = doc.required(message, "tool_call_id")?;
    e.bytes(b"\"functionResponse\":{\"name\":")?;
    let function = doc.required(call, "function")?;
    write_name(
        doc,
        doc.required(function, "name")?,
        namespace(doc, function)?,
        tools,
        e,
    )?;
    e.bytes(b",\"id\":")?;
    doc.write(id, e)?;
    let failed = match doc.member(message, "is_error")? {
        Some(n) => matches!(doc.node(n)?.value, Value::Bool(true)),
        None => false,
    };
    e.bytes(if failed {
        b",\"response\":{\"error\":"
    } else {
        b",\"response\":{\"result\":"
    })?;
    match doc.member(message, "content")? {
        Some(content) => match doc.node(content)?.value {
            Value::String(_) | Value::Text(_) | Value::Fragments | Value::Utf8Media => doc.write(content, e)?,
            Value::Array if blocks(doc, content)? => e.quoted_json(|e| block_text(doc, content, e))?,
            _ => e.quoted_json(|e| doc.write(content, e))?,
        },
        None => e.bytes(b"\"\"")?,
    }
    e.bytes(b"}")?;
    let mut nested = 0;
    for (part, inside) in result_media(doc, message)? {
        if inside {
            e.bytes(if nested == 0 { b",\"parts\":[{" } else { b",{" })?;
            super::media(view, part, e)?;
            e.bytes(b"}")?;
            nested += 1;
        }
    }
    if nested > 0 {
        e.bytes(b"]")?;
    }
    e.bytes(b"}")
}
/// Whether every element of an array result is a typed content block.
fn blocks(doc: &Document, content: usize) -> Result<bool> {
    for part in doc.children(content)? {
        if !(matches!(doc.node(part)?.value, Value::Object) && doc.member(part, "type")?.is_some()) {
            return Ok(false);
        }
    }
    Ok(true)
}
/// The text of the text blocks and the JSON of the other ones but media.
fn block_text(doc: &Document, content: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    for part in doc.children(content)? {
        if super::super::is(doc, part, "type", "text")? {
            let mut chars = doc.chars(doc.required(part, "text")?)?;
            while let Some(c) = chars.next_scalar()? {
                e.bytes(c.encode_utf8(&mut [0; 4]).as_bytes())?;
            }
        } else if !is_media(doc, part)? {
            let opaque = super::super::is(doc, part, "type", "opaque")?;
            let value = if opaque { doc.member(part, "value")? } else { None };
            doc.write(value.unwrap_or(part), e)?;
        }
    }
    Ok(())
}
