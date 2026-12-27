// The client side; the upstream side and the grammar both sides share are in
// `ck_provider::codec::responses::request::write::fields`.
use super::super::is;
pub(crate) use ck_provider::codec::responses::request::write::fields::*;
use ck_provider::codec::{Error, Result, document::Document, encode::Encoder};

pub(in crate::responses) fn write_echo(doc: &Document, e: &mut Encoder<'_, '_>) -> Result<()> {
    // Native declarations are copied as they are, which is the Responses shape only for a
    // Responses request; another protocol's, such as Anthropic web search, has none.
    if !natives(doc)?.is_empty() && !is(doc, doc.required(doc.root(), "x_ck")?, "original_protocol", "responses")? {
        return Err(Error::Unsupported);
    }
    e.bytes(b"{\"instructions\":")?;
    let mut instructions = None;
    for message in doc.children(doc.required(doc.root(), "messages")?)? {
        if ck_provider::codec::responses::request::write::instructions(doc, message)? {
            instructions = Some(doc.required(message, "content")?);
        }
    }
    match instructions {
        Some(value) => doc.write(value, e)?,
        None => e.bytes(b"null")?,
    }
    for field in doc.children(doc.root())? {
        let name = doc.node(field)?.name.ok_or(Error::Schema)?;
        let mut echoed = false;
        for repeated in [
            "max_completion_tokens",
            "response_format",
            "tools",
            "tool_choice",
            "parallel_tool_calls",
            "temperature",
            "top_p",
            "metadata",
        ] {
            echoed |= doc.name_is(name, repeated)?;
        }
        if echoed {
            e.bytes(b",")?;
            write_member(doc, field, e)?;
        }
    }
    if doc.member(doc.root(), "response_format")?.is_none()
        && let Some(text) = provider_text(doc)?
    {
        e.bytes(b",")?;
        write_member(doc, text, e)?;
    }
    let x = doc.required(doc.root(), "x_ck")?;
    if let Some(thinking) = doc.member(x, "thinking")? {
        ck_provider::codec::responses::request::write::write_reasoning_options(doc, x, thinking, false, e)?;
    }
    e.bytes(b"}")
}
