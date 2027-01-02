//! Native parts. Consecutive text or thought parts of a candidate share one canonical item and
//! block; any other part takes its own, holding a call, a result, media, code execution or a
//! signature.

use super::{Open, State};
use crate::codec::{
    Error, Result,
    client_tools::text,
    document::{Document, Value},
    encode::Encoder,
    event::{Kind, Scope},
    media::{self, Encoding, Media},
};
use ck_stream::Writer;

/// Part members with their own canonical record; the rest stay as block provenance.
const PART_KNOWN: &[&str] = &[
    "text",
    "thoughtSignature",
    "functionCall",
    "functionResponse",
    "inlineData",
    "executableCode",
    "codeExecutionResult",
];
/// Call and inline-data members with a canonical carrier; the rest stay as nested provenance.
const CALL_KNOWN: &[&str] = &["id", "name", "args"];
const INLINE_KNOWN: &[&str] = &["mimeType", "data"];

/// The part and its call and inline data, with the pointer prefix and known members of each.
type Groups = [(usize, &'static str, &'static [&'static str]); 3];
fn groups(doc: &Document, part: usize) -> Result<(Groups, usize)> {
    let mut groups = [(part, "", PART_KNOWN); 3];
    let mut count = 1;
    for (name, pointer, known) in [
        ("functionCall", "/functionCall", CALL_KNOWN),
        ("inlineData", "/inlineData", INLINE_KNOWN),
    ] {
        if let Some(n) = doc.member(part, name)? {
            groups[count] = (n, pointer, known);
            count += 1;
        }
    }
    Ok((groups, count))
}

/// The thought state of a part that may join its candidate's open block. A part with a member
/// that only its own block start can carry takes a block of its own (`None`), and so does one that
/// says `"thought": false`. So does a signature without text, or with an empty answer text: in
/// the open block it would sign text it did not come with.
fn continuation(doc: &Document, part: usize) -> Result<Option<bool>> {
    let (mut text, mut signature, mut thought) = (None, false, None);
    for member in doc.children(part)? {
        let name = doc.node(member)?.name.ok_or(Error::Schema)?;
        if doc.name_is(name, "text")? {
            text = Some(member);
        } else if doc.name_is(name, "thoughtSignature")? {
            signature = true;
        } else if doc.name_is(name, "thought")? {
            thought = Some(matches!(doc.node(member)?.value, Value::Bool(true)));
        } else {
            return Ok(None);
        }
    }
    let Some(text) = text.filter(|_| thought != Some(false)) else {
        return Ok(None);
    };
    let alone = signature && thought.is_none() && doc.string_is(text, "")?;
    Ok((!alone).then_some(thought.is_some()))
}

/// Whether a part holds a signature and at most says beside it whether it is a thought.
fn bare_signature(doc: &Document, part: usize) -> Result<bool> {
    for member in doc.children(part)? {
        let name = doc.node(member)?.name.ok_or(Error::Schema)?;
        if !(doc.name_is(name, "thoughtSignature")? || doc.name_is(name, "thought")?) {
            return Ok(false);
        }
    }
    Ok(doc.member(part, "thoughtSignature")?.is_some())
}

/// The correlation of a candidate's item; its records about one block add `block_index`.
fn item_scope(choice: u64, item: u64) -> Result<Scope> {
    Ok(Scope {
        choice_index: Some(choice),
        item_id: Some(media::local_id(b'i', item)?),
        ..Scope::default()
    })
}

impl State {
    pub(super) fn part(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        part: usize,
        slot: usize,
        grounding: Option<usize>,
    ) -> Result<()> {
        super::super::object(doc, part)?;
        let reasoning = match doc.member(part, "thought")? {
            Some(n) => match doc.node(n)?.value {
                Value::Bool(b) => b,
                _ => return Err(Error::Schema),
            },
            None => false,
        };
        let join = continuation(doc, part)?;
        if let Some(open) = self.choices[slot].open
            && join != Some(open.thought)
        {
            self.close(owner, slot)?;
        }
        let open = self.choices[slot].open;
        // Whether the part's block may stay open for the next part.
        let joins = join.is_some();
        let signature = doc.member(part, "thoughtSignature")?;
        let choice = &mut self.choices[slot];
        let index = choice.index;
        let (item, block) = match open {
            Some(open) => (open.item, open.block),
            None => {
                let block = choice.next_part;
                choice.next_part += 1;
                let item = self.next_item;
                self.next_item += 1;
                (item, block)
            }
        };
        let scope = Scope {
            block_index: Some(block),
            ..item_scope(index, item)?
        };
        if open.is_none() {
            self.start_part(owner, doc, part, scope, reasoning)?;
            if joins {
                self.choices[slot].open = Some(Open {
                    item,
                    block,
                    thought: reasoning,
                });
            }
        }
        // The last record of a part in a shared block says so, for the egress that keeps parts.
        let end: &[u8] = if joins { b",\"part_end\":true" } else { b"" };
        let text_end = if signature.is_some() { b"" } else { end };
        // A call's signature goes ahead of the call: an egress that gives it an item of its own
        // publishes that item first.
        let early = doc.member(part, "functionCall")?.is_some();
        if let Some(signature) = signature.filter(|_| early) {
            self.signature(owner, doc, signature, scope, end)?;
        }
        self.payload(owner, doc, part, scope, (slot, item), (reasoning, text_end))?;
        if let Some(metadata) = grounding {
            self.grounding(owner, doc, metadata, slot)?;
        }
        if let Some(signature) = signature.filter(|_| !early) {
            self.signature(owner, doc, signature, scope, end)?;
        }
        if !joins {
            self.end(owner, scope)?;
        } else if signature.is_some() {
            self.close(owner, slot)?;
        }
        Ok(())
    }
    fn signature(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        signature: usize,
        scope: Scope,
        end: &[u8],
    ) -> Result<()> {
        super::super::string(doc, signature)?;
        self.emitter.emit(
            owner,
            Kind::ReasoningSignature,
            scope,
            |e| {
                e.bytes(b",\"kind\":\"gemini\",\"final\":true,\"fragment\":")?;
                doc.write(signature, e)
            },
            |e| e.bytes(end),
        )?;
        Ok(())
    }
    /// Starts the item and block of a part that continues no open one.
    fn start_part(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        part: usize,
        scope: Scope,
        reasoning: bool,
    ) -> Result<()> {
        let bare = bare_signature(doc, part)?;
        // Without a thought, a signature alone signs the answer text.
        let kind = if doc.member(part, "text")?.is_some() || bare && !reasoning {
            if reasoning { "thinking" } else { "text" }
        } else if doc.member(part, "functionCall")?.is_some() {
            "function"
        } else if doc.member(part, "inlineData")?.is_some() {
            "media"
        } else {
            "opaque"
        };
        self.emitter.emit(
            owner,
            Kind::ItemStart,
            Scope {
                block_index: None,
                ..scope
            },
            |e| e.bytes(b",\"kind\":\"message\",\"role\":\"assistant\""),
            |_| Ok(()),
        )?;
        let (groups, count) = groups(doc, part)?;
        let missing_index = self.missing_index(scope);
        // A call or a signature alone gives a Responses message nothing to show.
        let call_only = kind == "function" || bare;
        self.emitter.emit(
            owner,
            Kind::BlockStart,
            scope,
            |e| {
                e.bytes(b",\"kind\":")?;
                e.string(kind)
            },
            |e| {
                super::synthetic([false; 2], false, missing_index, e)?;
                e.bytes(if call_only { b",\"call_only\":true" } else { b"" })?;
                super::super::provenance(doc, &groups[..count], e)
            },
        )?;
        Ok(())
    }
    /// Ends the block the candidate's last text or thought parts left open, when there is one.
    pub(super) fn close(&mut self, owner: &mut Writer, slot: usize) -> Result<()> {
        let choice = &mut self.choices[slot];
        let index = choice.index;
        let Some(open) = choice.open.take() else {
            return Ok(());
        };
        let scope = Scope {
            block_index: Some(open.block),
            ..item_scope(index, open.item)?
        };
        self.end(owner, scope)
    }
    /// Ends the block of `scope` and its item.
    fn end(&mut self, owner: &mut Writer, scope: Scope) -> Result<()> {
        self.emitter
            .emit(owner, Kind::BlockEnd, scope, |_| Ok(()), |_| Ok(()))?;
        self.emitter.emit(
            owner,
            Kind::ItemEnd,
            Scope {
                block_index: None,
                ..scope
            },
            |e| e.bytes(b",\"status\":\"completed\""),
            |_| Ok(()),
        )?;
        Ok(())
    }
    /// Publishes the part's text, call, result, media and code-execution payloads in order.
    /// `place` is the choice slot and the part's item number; `end` is added to the text record.
    fn payload(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        part: usize,
        scope: Scope,
        (slot, item): (usize, u64),
        (reasoning, end): (bool, &[u8]),
    ) -> Result<()> {
        if let Some(text) = doc.member(part, "text")? {
            super::super::string(doc, text)?;
            let key: &[u8] = if reasoning {
                b"{\"reasoning_content\":"
            } else {
                b"{\"content\":"
            };
            self.chunk(
                owner,
                scope,
                |e| {
                    e.bytes(key)?;
                    doc.write(text, e)?;
                    e.bytes(b"}")
                },
                None,
                None,
                |e| e.bytes(end),
            )?;
        }
        if let Some(call) = doc.member(part, "functionCall")? {
            self.call(owner, doc, call, scope, slot, item)?;
        }
        if let Some(result) = doc.member(part, "functionResponse")? {
            self.emitter.emit(
                owner,
                Kind::ToolResult,
                scope,
                |e| {
                    e.bytes(b",\"value\":")?;
                    doc.write(result, e)
                },
                |e| e.bytes(b",\"source\":{\"protocol\":\"gemini\"}"),
            )?;
        }
        if let Some(inline) = doc.member(part, "inlineData")? {
            self.inline(owner, doc, inline, scope, item)?;
        }
        for (field, phase) in [("executableCode", "code"), ("codeExecutionResult", "result")] {
            if let Some(value) = doc.member(part, field)? {
                self.emitter.emit(
                    owner,
                    Kind::CodeExecution,
                    scope,
                    |e| {
                        e.bytes(b",\"phase\":")?;
                        e.string(phase)?;
                        e.bytes(b",\"value\":")?;
                        doc.write(value, e)
                    },
                    |e| e.bytes(b",\"source\":{\"protocol\":\"gemini\"}"),
                )?;
            }
        }
        Ok(())
    }
    /// Inline media: its decoded bytes travel as data records under one media lifetime.
    fn inline(&mut self, owner: &mut Writer, doc: &Document, inline: usize, scope: Scope, item: u64) -> Result<()> {
        let data = doc.required(inline, "data")?;
        let Value::String(text) = doc.node(data)?.value else {
            return Err(Error::Schema);
        };
        let mime = doc.member(inline, "mimeType")?;
        let media = Media {
            node: data,
            id: media::local_id(b'm', item)?,
            data: Some(text),
            encoding: Encoding::Base64,
            kind: mime
                .map(|m| super::super::request_content::modality(doc, m))
                .transpose()?
                .unwrap_or("document"),
            mime,
        };
        media::publish(doc, media, &mut self.emitter, owner, scope)?;
        Ok(())
    }
    /// A whole function call: start, one arguments delta, end. A function that stands for a
    /// client's tool is published as a call of that tool.
    fn call(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        call: usize,
        mut scope: Scope,
        slot: usize,
        item: u64,
    ) -> Result<()> {
        let name = doc.required(call, "name")?;
        super::super::string(doc, name)?;
        let choice = &mut self.choices[slot];
        let tool = choice.next_tool;
        choice.next_tool += 1;
        scope.tool_index = Some(tool);
        scope.tool_call_id = Some(media::local_id(b't', item)?);
        let client = if self.tools.is_empty() {
            None
        } else {
            self.tools.by_wire(&text(doc, name)?)
        };
        let custom = client.is_some_and(|tool| tool.custom);
        self.emitter.emit(
            owner,
            Kind::ToolStart,
            scope,
            |e| {
                e.bytes(if custom {
                    b",\"kind\":\"custom\",\"arguments_format\":\"text\",\"name\":"
                } else {
                    b",\"kind\":\"function\",\"arguments_format\":\"json\",\"name\":"
                })?;
                let Some(tool) = client else {
                    return doc.write(name, e);
                };
                e.string(&tool.name)?;
                if !tool.namespace.is_empty() {
                    e.bytes(b",\"namespace\":")?;
                    e.string(&tool.namespace)?;
                }
                Ok(())
            },
            |e| {
                e.bytes(b",\"source\":{\"protocol\":\"gemini\",\"ids\":{")?;
                if let Some(id) = doc.member(call, "id")? {
                    e.bytes(b"\"id\":")?;
                    doc.write(id, e)?;
                }
                e.bytes(b"}}")
            },
        )?;
        if let Some(args) = doc.member(call, "args")? {
            super::super::object(doc, args)?;
            self.chunk(
                owner,
                scope,
                |e| {
                    e.bytes(b"{\"tool_calls\":[{\"index\":")?;
                    e.unsigned(tool)?;
                    e.bytes(b",\"function\":{\"arguments\":")?;
                    write_arguments(doc, args, custom, e)?;
                    e.bytes(b"}}]}")
                },
                None,
                None,
                |_| Ok(()),
            )?;
        }
        self.emitter.emit(
            owner,
            Kind::ToolEnd,
            scope,
            |e| {
                e.bytes(b",\"status\":\"completed\"")?;
                e.bytes(if custom { b"" } else { b",\"valid_json\":true" })
            },
            |_| Ok(()),
        )?;
        Ok(())
    }
}
/// Writes a call's arguments as a JSON string; a custom tool's are its `input` text, or as they
/// are in another shape.
fn write_arguments(doc: &Document, args: usize, custom: bool, e: &mut Encoder<'_, '_>) -> Result<()> {
    match doc.member(args, "input")? {
        Some(input) if custom && matches!(doc.node(input)?.value, Value::String(_)) => doc.write(input, e),
        _ => e.quoted_json(|e| doc.write(args, e)),
    }
}
