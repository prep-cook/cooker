//! Keep tool results ahead of intervening instructions without buffering message bodies.
use super::{At, Document, Encoder, Error, RequestView, Result, Value, content, originals, parts};
use crate::boundary::member;
use crate::codec::anthropic::{
    content::{history, system},
    is,
};
use crate::codec::client_tools::{ClientTools, from_responses, text};

/// Separate blocks keep the original text boundaries and cache directives.
pub(super) fn system_blocks(
    view: RequestView<'_>,
    messages: usize,
    leading: usize,
    unbound_replay: bool,
    e: &mut Encoder<'_, '_>,
) -> Result<()> {
    let mut first = true;
    e.bytes(b"[")?;
    for (index, message) in view.document.children(messages)?.take(leading).enumerate() {
        let at = At {
            message: index as u64,
            unbound_replay,
            searched: false,
        };
        blocks(view, message, at, &mut first, e)?;
    }
    e.bytes(b"]")
}

fn blocks(view: RequestView<'_>, message: usize, at: At, first: &mut bool, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = view.document;
    let node = doc.required(message, "content")?;
    if matches!(doc.node(node)?.value, Value::Array) {
        return parts(view, node, at, first, e);
    }
    if !*first {
        e.bytes(b",")?;
    }
    *first = false;
    e.bytes(br#"{"type":"text","text":"#)?;
    doc.write(node, e)?;
    originals(doc, message, e)?;
    e.bytes(b"}")
}

pub(super) fn tool_call(
    doc: &Document,
    call: usize,
    client: &ClientTools,
    attrs: Option<usize>,
    e: &mut Encoder<'_, '_>,
) -> Result<()> {
    e.bytes(b"{\"type\":")?;
    if let Some(entry) = history(doc, call)?
        && let Some(native) = doc.member(entry, "native_type")?
    {
        doc.write(native, e)?;
    } else {
        e.string(if is(doc, call, "type", "server")? {
            "server_tool_use"
        } else {
            "tool_use"
        })?;
    }
    if let Some(namespace) = doc.member(call, "namespace")? {
        e.bytes(b",\"server_name\":")?;
        doc.write(namespace, e)?;
    }
    member(doc, call, "id", e)?;
    let function = doc.required(call, "function")?;
    if from_responses(doc)?
        && let Some(namespace) = doc.member(function, "namespace")?
    {
        let name = text(doc, doc.required(function, "name")?)?;
        e.bytes(b",\"name\":")?;
        e.string(&client.wire(&text(doc, namespace)?, &name))?;
    } else {
        member(doc, function, "name", e)?;
    }
    if let Some(input) = doc.member(function, "arguments")? {
        e.bytes(b",\"input\":")?;
        if is(doc, call, "type", "custom")? {
            e.bytes(b"{\"input\":")?;
            doc.write(input, e)?;
            e.bytes(b"}")?;
        } else if is(doc, call, "arguments_format", "invalid_json")? {
            e.bytes(b"{}")?;
        } else {
            doc.write(input, e)?;
        }
    }
    if let Some(attrs) = attrs {
        super::document::members(doc, attrs, e)?;
    }
    originals(doc, call, e)?;
    e.bytes(b"}")
}

pub(super) fn result_block(view: RequestView<'_>, message: usize, at: At, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = view.document;
    e.bytes(br#"{"type":"tool_result","tool_use_id":"#)?;
    doc.write(doc.required(message, "tool_call_id")?, e)?;
    if let Some(value) = doc.member(message, "content")? {
        e.bytes(br#","content":"#)?;
        content(view, value, at, e)?;
    }
    e.bytes(b"}")
}

fn result(doc: &Document, message: usize) -> Result<bool> {
    if is(doc, message, "role", "tool")? {
        return Ok(true);
    }
    if is(doc, message, "role", "user")?
        && let Some(content) = doc.member(message, "content")?
        && matches!(doc.node(content)?.value, Value::Array)
        && let Some(first) = doc.node(content)?.first
    {
        return is(doc, first, "type", "tool_result");
    }
    Ok(false)
}

/// Stop at the last available result, even for a partial reply. Leave trailing reminders alone.
pub(super) fn after_calls(view: RequestView<'_>, call: usize, mut at: At, e: &mut Encoder<'_, '_>) -> Result<u64> {
    let doc = view.document;
    let mut next = doc.node(call)?.next;
    let mut reminder = false;
    let mut index = at.message;
    let mut end = at.message;
    while let Some(message) = next {
        index += 1;
        at.searched |= super::replay::search(doc, message)?;
        if system(doc, message)? {
            reminder = true;
        } else if result(doc, message)? {
            if reminder {
                end = index;
            }
        } else if !super::replay::empty_assistant(doc, message, At { message: index, ..at })? {
            break;
        }
        next = doc.node(message)?.next;
    }
    if end == at.message {
        return Ok(end + 1);
    }
    e.bytes(br#",{"role":"user","content":["#)?;
    let mut first = true;
    for instructions in [false, true] {
        let mut message = call;
        for index in at.message + 1..=end {
            message = doc.node(message)?.next.ok_or(Error::Schema)?;
            if system(doc, message)? != instructions {
                continue;
            }
            let position = At { message: index, ..at };
            if is(doc, message, "role", "tool")? {
                if !first {
                    e.bytes(b",")?;
                }
                first = false;
                result_block(view, message, position, e)?;
            } else {
                blocks(view, message, position, &mut first, e)?;
            }
        }
    }
    e.bytes(b"]}")?;
    Ok(end + 1)
}
