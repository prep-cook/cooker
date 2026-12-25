//! Another protocol's history as Chat messages. Chat wants every call of a turn in one
//! assistant message with the results right behind it, and many Chat servers take one system
//! message, at the start only.
use super::super::request_content::write_part;
use super::super::request_controls::from_chat;
use super::tools::Tools;
use super::write::{write_message, write_tool_results};
use super::*;
use crate::codec::client_tools::{from_responses, kind_is, opaque_item, text};

/// Writes the value of `messages`.
pub(super) fn write_messages(
    view: RequestView<'_>,
    messages: usize,
    tools: &Tools,
    e: &mut Encoder<'_, '_>,
) -> Result<()> {
    let doc = view.document;
    let (chat, responses) = (from_chat(doc)?, from_responses(doc)?);
    let mut out = Items { first: true };
    let mut leading = Vec::new();
    let mut turn = Turn::default();
    let mut start = !chat;
    e.bytes(b"[")?;
    for message in doc.children(messages)? {
        let role = doc.required(message, "role")?;
        let system = !chat && (doc.string_is(role, "system")? || doc.string_is(role, "developer")?);
        if system && start {
            leading.push(message);
            continue;
        }
        if start {
            start = false;
            write_system(view, &leading, &mut out, e)?;
        }
        if responses && doc.string_is(role, "assistant")? {
            if turn.closed_by(doc, message)? {
                std::mem::take(&mut turn).write(view, tools, &mut out, e)?;
            }
            turn.add(doc, message)?;
            continue;
        }
        std::mem::take(&mut turn).write(view, tools, &mut out, e)?;
        if system {
            write_system(view, &[message], &mut out, e)?;
        } else if responses && doc.string_is(role, "tool")? {
            out.next(e)?;
            write_output(view, message, e)?;
        } else if write_tool_results(view, message, &mut out, e)? {
            out.next(e)?;
            write_message(view, message, e)?;
        }
    }
    if start {
        write_system(view, &leading, &mut out, e)?;
    }
    turn.write(view, tools, &mut out, e)?;
    e.bytes(b"]")
}

/// Separates the messages written so far.
pub(super) struct Items {
    first: bool,
}

impl Items {
    pub fn next(&mut self, e: &mut Encoder<'_, '_>) -> Result<()> {
        e.bytes(if self.first { b"" } else { b"," })?;
        self.first = false;
        Ok(())
    }
}

/// Writes system and developer messages as one system message, their parts in order.
fn write_system(view: RequestView<'_>, messages: &[usize], out: &mut Items, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = view.document;
    let mut contents = Vec::new();
    for &message in messages {
        contents.extend(doc.member(message, "content")?);
    }
    if contents.is_empty() {
        return Ok(());
    }
    out.next(e)?;
    e.bytes(b"{\"role\":\"system\",\"content\":")?;
    write_contents(view, &contents, e)?;
    e.bytes(b"}")
}

/// Writes one string content as it is, and anything else as the parts of all `contents`
/// that Chat has.
fn write_contents(view: RequestView<'_>, contents: &[usize], e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = view.document;
    if let &[content] = contents
        && !matches!(doc.node(content)?.value, Value::Array)
    {
        return doc.write(content, e);
    }
    let mut first = true;
    for &content in contents {
        if !matches!(doc.node(content)?.value, Value::Array) {
            e.bytes(if first { b"[" } else { b"," })?;
            first = false;
            e.bytes(b"{\"type\":\"text\",\"text\":")?;
            doc.write(content, e)?;
            e.bytes(b"}")?;
            continue;
        }
        for part in doc.children(content)? {
            if shown(doc, part)? {
                e.bytes(if first { b"[" } else { b"," })?;
                first = false;
                write_part(view, part, e)?;
            }
        }
    }
    e.bytes(if first { b"\"\"" } else { b"]" })
}

/// Whether a part is content of a Chat message, not reasoning or a Responses item.
fn shown(doc: &Document, part: usize) -> Result<bool> {
    for kind in ["reasoning", "reasoning_summary", "encrypted", "redacted", "opaque"] {
        if kind_is(doc, part, kind)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether a Responses item Chat has no form for may be left out: `additional_tools` go to
/// `tools`, and a hosted search left its findings in the answer behind it.
pub fn left_out(doc: &Document, item: usize) -> Result<bool> {
    Ok(kind_is(doc, item, "additional_tools")? || kind_is(doc, item, "web_search_call")?)
}

/// Consecutive Responses items of the assistant: its reasoning, its text and its calls.
#[derive(Default)]
struct Turn {
    reasoning: Vec<usize>,
    contents: Vec<usize>,
    calls: Vec<usize>,
}

impl Turn {
    /// Whether `message` starts another assistant message: a second text does, unless calls
    /// still wait for their results.
    fn closed_by(&self, doc: &Document, message: usize) -> Result<bool> {
        Ok(!self.contents.is_empty() && self.calls.is_empty() && doc.member(message, "tool_calls")?.is_none())
    }

    fn add(&mut self, doc: &Document, message: usize) -> Result<()> {
        if let Some(calls) = doc.member(message, "tool_calls")? {
            for call in doc.children(calls)? {
                self.calls.push(call);
            }
        }
        let Some(content) = doc.member(message, "content")? else {
            return Ok(());
        };
        if opaque_item(doc, message)?.is_some() {
            return Ok(());
        }
        if !matches!(doc.node(content)?.value, Value::Array) {
            self.contents.push(content);
            return Ok(());
        }
        let (mut text, mut full, mut summary, mut foreign) = (false, Vec::new(), Vec::new(), false);
        for part in doc.children(content)? {
            text |= shown(doc, part)?;
            foreign |= kind_is(doc, part, "encrypted")?;
            if kind_is(doc, part, "reasoning")? {
                full.push(part);
            } else if kind_is(doc, part, "reasoning_summary")? {
                summary.push(part);
            }
        }
        if text {
            self.contents.push(content);
        }
        // Reasoning with encrypted content belongs to the provider that can read it.
        if !foreign {
            self.reasoning.extend(if full.is_empty() { summary } else { full });
        }
        Ok(())
    }

    fn write(self, view: RequestView<'_>, tools: &Tools, out: &mut Items, e: &mut Encoder<'_, '_>) -> Result<()> {
        if self.reasoning.is_empty() && self.contents.is_empty() && self.calls.is_empty() {
            return Ok(());
        }
        let doc = view.document;
        out.next(e)?;
        e.bytes(b"{\"role\":\"assistant\"")?;
        if !self.contents.is_empty() {
            e.bytes(b",\"content\":")?;
            write_contents(view, &self.contents, e)?;
        } else if self.calls.is_empty() {
            e.bytes(b",\"content\":\"\"")?;
        }
        for (i, &call) in self.calls.iter().enumerate() {
            e.bytes(if i == 0 { b",\"tool_calls\":[" } else { b"," })?;
            write_call(doc, call, tools, e)?;
        }
        e.bytes(if self.calls.is_empty() { b"" } else { b"]" })?;
        for (i, &part) in self.reasoning.iter().enumerate() {
            e.bytes(if i == 0 {
                b",\"reasoning_content\":\"".as_slice()
            } else {
                b"\\n"
            })?;
            doc.write_contents(doc.required(part, "text")?, e)?;
        }
        e.bytes(if self.reasoning.is_empty() { b"}" } else { b"\"}" })
    }
}

/// Writes a function or custom call under the name its tool has in `tools`.
fn write_call(doc: &Document, call: usize, tools: &Tools, e: &mut Encoder<'_, '_>) -> Result<()> {
    let function = doc.required(call, "function")?;
    let name = text(doc, doc.required(function, "name")?)?;
    let namespace = match doc.member(function, "namespace")? {
        Some(namespace) => text(doc, namespace)?,
        None => String::new(),
    };
    e.bytes(b"{\"id\":")?;
    doc.write(doc.required(call, "id")?, e)?;
    e.bytes(b",\"type\":\"function\",\"function\":{\"name\":")?;
    e.string(&tools.client.wire(&namespace, &name))?;
    if let Some(arguments) = doc.member(function, "arguments")? {
        e.bytes(b",\"arguments\":")?;
        let format = doc.required(call, "arguments_format")?;
        if doc.string_is(format, "text")? {
            e.quoted_json(|e| {
                e.bytes(b"{\"input\":")?;
                doc.write(arguments, e)?;
                e.bytes(b"}")
            })?;
        } else if doc.string_is(format, "invalid_json")? {
            doc.write(arguments, e)?;
        } else {
            e.quoted_json(|e| doc.write(arguments, e))?;
        }
    }
    e.bytes(b"}}")
}

/// Writes a Responses call output as a `tool` message; an output that is neither a string nor
/// content parts is its JSON text.
fn write_output(view: RequestView<'_>, message: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = view.document;
    e.bytes(b"{\"role\":\"tool\",\"tool_call_id\":")?;
    doc.write(doc.required(message, "tool_call_id")?, e)?;
    e.bytes(b",\"content\":")?;
    match doc.member(message, "content")? {
        None => e.bytes(b"\"\"")?,
        Some(content) => match doc.node(content)?.value {
            Value::Null => e.bytes(b"\"\"")?,
            Value::Object | Value::Bool(_) | Value::Number(_) | Value::Unsigned(_) => {
                e.quoted_json(|e| doc.write(content, e))?;
            }
            _ => write_contents(view, &[content], e)?,
        },
    }
    e.bytes(b"}")
}
