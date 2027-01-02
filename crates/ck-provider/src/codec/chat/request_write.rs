use super::super::request_content::write_part;
use super::tools::Tools;
use super::turns::{Items, write_messages};
use super::*;
use crate::codec::client_tools::text;
use crate::codec::document::Name;

pub(super) fn write_request(
    view: RequestView<'_>,
    tools: &Tools,
    streaming: bool,
    e: &mut Encoder<'_, '_>,
) -> Result<()> {
    let doc = view.document;
    let root = doc.root();
    let x = doc.required(root, "x_ck")?;
    e.bytes(b"{")?;
    let mut first = true;
    let native = super::super::request_controls::from_chat(doc)?;
    for child in doc.children(root)? {
        let name = doc.node(child)?.name.ok_or(Error::Schema)?;
        if doc.name_is(name, "x_ck")?
            || doc.name_is(name, "stream")?
            || (!native && left_out(doc, name, tools)?)
            || (doc.name_is(name, "response_format")? && gemini::plain_text(doc, child)?)
        {
            continue;
        }
        if !first {
            e.bytes(b",")?;
        }
        first = false;
        if doc.name_is(name, "tools")? && doc.member(x, "chat_legacy_functions")?.is_some() {
            e.bytes(b"\"functions\":[")?;
            for (i, tool) in doc.children(child)?.enumerate() {
                if i != 0 {
                    e.bytes(b",")?;
                }
                super::super::request_controls::write(doc, doc.required(tool, "function")?, e)?;
            }
            e.bytes(b"]")?;
        } else if doc.name_is(name, "tool_choice")? && doc.member(x, "chat_legacy_choice")?.is_some() {
            e.bytes(b"\"function_call\":")?;
            if matches!(doc.node(child)?.value, Value::Object) {
                super::super::request_controls::write(doc, doc.required(child, "function")?, e)?;
            } else {
                super::super::request_controls::write(doc, child, e)?;
            }
        } else {
            doc.write_name(name, e)?;
            e.bytes(b":")?;
            if doc.name_is(name, "messages")? {
                write_messages(view, child, tools, e)?;
            } else if doc.name_is(name, "tools")? && !native {
                tools.write(doc, child, e)?;
            } else if doc.name_is(name, "tool_choice")? && !native {
                tools.write_choice(doc, child, e)?;
            } else if doc.name_is(name, "response_format")? && super::json_schema::from_gemini(doc)? {
                write_gemini_format(doc, child, e)?;
            } else {
                super::super::request_controls::write(doc, child, e)?;
            }
        }
    }
    e.bytes(if first { b"" } else { b"," })?;
    // `additional_tools` items alone may declare a Responses client's tools.
    if !tools.client.is_empty() && doc.member(root, "tools")?.is_none() {
        e.bytes(b"\"tools\":")?;
        tools.write(doc, root, e)?;
        e.bytes(b",")?;
    }
    e.bytes(b"\"stream\":")?;
    e.bytes(if streaming { b"true" } else { b"false" })?;
    write_thinking(doc, x, native, e)?;
    gemini::write_settings(doc, x, e)?;
    super::super::provenance::request_members(doc, root, None, &[], &["x_ck"], e)?;
    e.bytes(b"}")
}

fn write_thinking(doc: &Document, x: usize, native: bool, e: &mut Encoder<'_, '_>) -> Result<()> {
    if let Some(thinking) = doc.member(x, "thinking")? {
        if native {
            for (from, to) in [("effort", "reasoning_effort"), ("native", "reasoning")] {
                if let Some(value) = doc.member(thinking, from)? {
                    e.bytes(b",")?;
                    e.string(to)?;
                    e.bytes(b":")?;
                    doc.write(value, e)?;
                }
            }
        } else if let Some(effort) = effort(doc, thinking)? {
            e.bytes(b",\"reasoning_effort\":")?;
            e.string(&effort)?;
        }
    }
    Ok(())
}

/// Whether another protocol's root member stays behind: Chat's `store` and `metadata` are for
/// completions the client itself stores, and tool settings need tools.
fn left_out(doc: &Document, name: Name, tools: &Tools) -> Result<bool> {
    for key in ["store", "metadata", "tools", "tool_choice", "parallel_tool_calls"] {
        if doc.name_is(name, key)? {
            return Ok(matches!(key, "store" | "metadata") || tools.omits(key));
        }
    }
    Ok(false)
}
/// The `reasoning_effort` of another protocol's thinking settings: `none` when it is off, else
/// its effort, else the level of its budget.
fn effort(doc: &Document, thinking: usize) -> Result<Option<String>> {
    if let Some(enabled) = doc.member(thinking, "enabled")?
        && matches!(doc.node(enabled)?.value, Value::Bool(false))
    {
        return Ok(Some("none".to_owned()));
    }
    if let Some(effort) = doc.member(thinking, "effort")?
        && !matches!(doc.node(effort)?.value, Value::Null)
    {
        return Ok(Some(text(doc, effort)?.to_ascii_lowercase()));
    }
    let Some(budget) = doc.member(thinking, "budget_tokens")? else {
        return Ok(None);
    };
    let budget = i64::try_from(doc.unsigned(budget)?).unwrap_or(i64::MAX);
    Ok(crate::thinking::convert_budget_to_level(budget).map(str::to_owned))
}
/// Writes Gemini JSON mode as a `json_schema` format with a fixed name, or `json_object` when it
/// has no schema.
fn write_gemini_format(doc: &Document, format: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    let Some(schema) = gemini::json_mode(doc, format)? else {
        return e.bytes(b"{\"type\":\"json_object\"}");
    };
    e.bytes(b"{\"type\":\"json_schema\",\"json_schema\":{\"name\":\"response\",\"schema\":")?;
    gemini::write_schema(doc, schema, e)?;
    e.bytes(b"}}")
}
/// Writes each tool result of `message` as a `tool` message ahead of the rest of the turn;
/// returns whether parts other than tool results remain. Chat has no field for a failed result:
/// a Gemini `error` goes as the JSON object it came in, another one behind the word `Error`.
pub(super) fn write_tool_results(
    view: RequestView<'_>,
    message: usize,
    out: &mut Items,
    e: &mut Encoder<'_, '_>,
) -> Result<bool> {
    let doc = view.document;
    let Some(content) = doc.member(message, "content")? else {
        return Ok(true);
    };
    if !matches!(doc.node(content)?.value, Value::Array) {
        return Ok(true);
    }
    let mut rest = doc.node(content)?.first.is_none();
    for part in doc.children(content)? {
        if !doc.string_is(doc.required(part, "type")?, "tool_result")? {
            rest = true;
            continue;
        }
        out.next(e)?;
        e.bytes(b"{\"role\":\"tool\",\"tool_call_id\":")?;
        doc.write(doc.required(part, "tool_call_id")?, e)?;
        if let Some(gemini::Outcome::Error(_)) = gemini::outcome(doc, part)? {
            let response = doc.required(doc.required(part, "result")?, "response")?;
            e.bytes(b",\"content\":")?;
            e.quoted_json(|e| doc.write(response, e))?;
        } else if !gemini::write_outcome(doc, part, "content", e)? {
            write_result(view, part, e)?;
        }
        e.bytes(b"}")?;
    }
    Ok(rest)
}
/// Writes an Anthropic result's content: its text joined unless it has an image or a document.
fn write_result(view: RequestView<'_>, part: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = view.document;
    let failed = match doc.member(part, "is_error")? {
        Some(node) => matches!(doc.node(node)?.value, Value::Bool(true)),
        None => false,
    };
    let mut items = Vec::new();
    if let Some(content) = doc.member(part, "content")? {
        items.extend(doc.children(content)?);
    }
    let mut texts = true;
    for &item in &items {
        texts &= doc.string_is(doc.required(item, "type")?, "text")?
            && crate::codec::anthropic::content::document_group(doc, item)?.is_none();
    }
    if texts {
        e.bytes(b",\"content\":\"")?;
        e.bytes(if failed { b"Error: " } else { b"" })?;
        for item in items {
            doc.write_contents(doc.required(item, "text")?, e)?;
        }
        return e.bytes(b"\"");
    }
    e.bytes(b",\"content\":[")?;
    if failed {
        e.bytes(b"{\"type\":\"text\",\"text\":\"Error:\"},")?;
    }
    for (i, item) in items.into_iter().enumerate() {
        e.bytes(if i == 0 { b"" } else { b"," })?;
        write_part(view, item, e)?;
    }
    e.bytes(b"]")
}
pub(super) fn write_message(view: RequestView<'_>, message: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = view.document;
    let native = super::super::request_controls::from_chat(doc)?;
    let mut reasoning = None;
    e.bytes(b"{")?;
    for (i, field) in doc.children(message)?.enumerate() {
        if i != 0 {
            e.bytes(b",")?;
        }
        let name = doc.node(field)?.name.ok_or(Error::Schema)?;
        if doc.name_is(name, "tool_calls")? {
            let x = doc.required(doc.root(), "x_ck")?;
            let mut legacy = false;
            if let Some(calls) = doc.member(x, "chat_legacy_calls")? {
                for call in doc.origins(message)? {
                    legacy |= doc.node(call)?.parent == Some(calls);
                }
            }
            if legacy {
                e.bytes(b"\"function_call\":")?;
                let call = doc.node(field)?.first.ok_or(Error::Schema)?;
                let verbatim = doc.string_is(doc.required(call, "arguments_format")?, "invalid_json")?;
                write_function(doc, doc.required(call, "function")?, (false, verbatim), e)?;
            } else {
                e.bytes(b"\"tool_calls\":[")?;
                for (j, call) in doc.children(field)?.enumerate() {
                    if j != 0 {
                        e.bytes(b",")?;
                    }
                    let format = doc.required(call, "arguments_format")?;
                    let custom = doc.string_is(format, "text")?;
                    let verbatim = custom || doc.string_is(format, "invalid_json")?;
                    e.bytes(b"{")?;
                    let mut first = true;
                    for member in doc.children(call)? {
                        let name = doc.node(member)?.name.ok_or(Error::Schema)?;
                        if doc.name_is(name, "arguments_format")? {
                            continue;
                        }
                        if !first {
                            e.bytes(b",")?;
                        }
                        first = false;
                        if doc.name_is(name, "function")? {
                            e.string(if custom { "custom" } else { "function" })?;
                            e.bytes(b":")?;
                            write_function(doc, member, (custom, verbatim), e)?;
                        } else {
                            doc.write_name(name, e)?;
                            e.bytes(b":")?;
                            super::super::request_controls::write(doc, member, e)?;
                        }
                    }
                    super::super::request_controls::members(doc, call, &mut first, e)?;
                    super::super::provenance::request_members(doc, call, None, &[], &[], e)?;
                    e.bytes(b"}")?;
                }
                e.bytes(b"]")?;
            }
        } else {
            doc.write_name(name, e)?;
            e.bytes(b":")?;
            if doc.name_is(name, "content")? && matches!(doc.node(field)?.value, Value::Array) {
                write_content(view, field, native, e)?;
                reasoning = (!native).then_some(field);
            } else {
                super::super::request_controls::write(doc, field, e)?;
            }
        }
    }
    if let Some(content) = reasoning {
        write_reasoning(doc, content, e)?;
    }
    super::super::request_controls::members(doc, message, &mut false, e)?;
    super::super::provenance::request_members(doc, message, None, &[], &[], e)?;
    e.bytes(b"}")
}
/// Writes a content array; for another protocol's history it leaves out thinking, which
/// [`write_reasoning`] carries, and redacted blocks, which Chat cannot replay. Chat requires at
/// least one part in a content array.
fn write_content(view: RequestView<'_>, content: usize, native: bool, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = view.document;
    let mut first = true;
    for part in doc.children(content)? {
        let kind = doc.required(part, "type")?;
        if (!native && (doc.string_is(kind, "reasoning")? || doc.string_is(kind, "redacted")?))
            || doc.string_is(kind, "tool_result")?
        {
            continue;
        }
        e.bytes(if first { b"[" } else { b"," })?;
        first = false;
        write_part(view, part, e)?;
    }
    // Another protocol's turn left with no part, such as a Gemini model turn holding only calls,
    // is empty text, as Claude history is; a Chat client's own `[]` returns as it came.
    e.bytes(match (first, native) {
        (false, _) => b"]".as_slice(),
        (true, false) => b"\"\"",
        (true, true) => b"[]",
    })
}
/// Writes the visible thinking of another protocol's history as `reasoning_content`, blocks joined by a
/// newline; signatures stay behind (owner ruling 2026-11-15).
fn write_reasoning(doc: &Document, content: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    let mut first = true;
    for part in doc.children(content)? {
        if !doc.string_is(doc.required(part, "type")?, "reasoning")? {
            continue;
        }
        e.bytes(if first {
            b",\"reasoning_content\":\"".as_slice()
        } else {
            b"\\n"
        })?;
        first = false;
        doc.write_contents(doc.required(part, "text")?, e)?;
    }
    if first { Ok(()) } else { e.bytes(b"\"") }
}
/// `verbatim` arguments are a string written as it is: custom input, or function arguments
/// that were not JSON.
fn write_function(
    doc: &Document,
    function: usize,
    (custom, verbatim): (bool, bool),
    e: &mut Encoder<'_, '_>,
) -> Result<()> {
    e.bytes(b"{")?;
    for (i, field) in doc.children(function)?.enumerate() {
        if i != 0 {
            e.bytes(b",")?;
        }
        let name = doc.node(field)?.name.ok_or(Error::Schema)?;
        if doc.name_is(name, "arguments")? {
            e.string(if custom { "input" } else { "arguments" })?;
            e.bytes(b":")?;
            if verbatim {
                doc.write(field, e)?;
            } else {
                e.quoted_json(|e| doc.write(field, e))?;
            }
        } else {
            doc.write_name(name, e)?;
            e.bytes(b":")?;
            super::super::request_controls::write(doc, field, e)?;
        }
    }
    super::super::request_controls::members(doc, function, &mut false, e)?;
    super::super::provenance::request_members(doc, function, None, &[], &[], e)?;
    e.bytes(b"}")
}
