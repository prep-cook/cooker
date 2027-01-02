//! Only live, unrestricted searches without functions beside them are sent to the public search tool.
use super::{is, request_foreign::starts_with};
use crate::codec::{
    Result,
    document::{Document, Value},
    search::request,
};

/// Whether the request becomes a search. Beside functions the search is left out: the next
/// turn would have to return the server's own tool steps, which no other protocol carries,
/// and a key without paid search would lose its functions too.
pub(in crate::codec) fn selected(doc: &Document, client_functions: bool) -> Result<bool> {
    Ok(!client_functions && enabled(doc)? && !functions(doc)?)
}

pub(super) fn functions(doc: &Document) -> Result<bool> {
    let Some(tools) = doc.member(doc.root(), "tools")? else {
        return Ok(false);
    };
    for tool in doc.children(tools)? {
        if is(doc, tool, "type", "function")? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn enabled(doc: &Document) -> Result<bool> {
    if let Some(choice) = doc.member(doc.root(), "tool_choice")?
        && !matches!(doc.node(choice)?.value, Value::Null)
        && (!matches!(doc.node(choice)?.value, Value::String(_) | Value::Text(_)) || !doc.string_is(choice, "auto")?)
    {
        return Ok(false);
    }
    let Some(x) = doc.member(doc.root(), "x_ck")? else {
        return Ok(false);
    };
    if is(doc, x, "original_protocol", "chat")? {
        return match request::chat_options(doc)? {
            Some(options) => unrestricted(doc, options),
            None => Ok(false),
        };
    }
    let responses = is(doc, x, "original_protocol", "responses")?;
    let messages = is(doc, x, "original_protocol", "anthropic")?;
    let Some(tools) = doc.member(x, "tools")?.filter(|_| responses || messages) else {
        return Ok(false);
    };
    let mut found = false;
    for entry in doc.children(tools)? {
        let tool = doc.required(entry, "declaration")?;
        let kind = doc.required(tool, "type")?;
        let search = if responses {
            request::kind(doc, tool)? || starts_with(doc, kind, "web_search_preview")?
        } else {
            starts_with(doc, kind, "web_search_2025")?
        };
        if search && request::live(doc, tool)? {
            if !unrestricted(doc, tool)? {
                return Ok(false);
            }
            found = true;
        }
    }
    Ok(found)
}

fn unrestricted(doc: &Document, options: usize) -> Result<bool> {
    for list in request::domain_fields(doc, options)?.into_iter().flatten() {
        if !matches!(doc.node(list)?.value, Value::Array | Value::Null) || doc.node(list)?.first.is_some() {
            return Ok(false);
        }
    }
    Ok(true)
}

// Hosted calls are history, not outstanding client functions.
pub(super) fn call(doc: &Document, call: usize) -> Result<bool> {
    Ok(is(doc, call, "type", "server")?
        && doc.member(call, "namespace")?.is_none()
        && is(doc, doc.required(call, "function")?, "name", "web_search")?)
}

pub(in crate::codec) fn result(doc: &Document, part: usize) -> Result<bool> {
    for entry in doc.origins(part)? {
        if is(doc, entry, "native_type", "web_search_tool_result")? {
            return Ok(true);
        }
    }
    Ok(false)
}
