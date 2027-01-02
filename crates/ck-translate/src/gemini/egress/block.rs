//! An open part and the strings it collects.

use super::{
    Egress,
    part::{empty_part, move_absorbed},
};
use ck_provider::codec::{
    Error, Result,
    document::{Document, Value},
    encode,
    event::LocalId,
    pieces::Pieces,
};
use ck_stream::{ScratchLease, Writer};

pub(super) struct Block {
    pub(super) item: LocalId,
    pub(super) index: u64,
    pub(super) choice: u64,
    /// The native part under construction, at the document root.
    pub(super) document: Document,
    /// The part's strings that are still arriving.
    pub(super) strings: Pieces,
    /// The node of an open call's arguments.
    pub(super) arguments: Option<usize>,
    pub(super) media: Option<usize>,
    pub(super) web_search: bool,
    pub(super) support: Option<usize>,
    pub(super) streamed_bytes: u64,
    pub(super) thought: bool,
    /// Chat thought and text blocks can stay open together until the choice finishes.
    pub(super) chat_thought: bool,
    /// A streamed part holds its latest text until more text, its signature or its end arrives.
    pub(super) held: bool,
    /// A buffered part whose content so far was written ahead of a tool call outside any block,
    /// or at the end of one native part of several.
    pub(super) split: bool,
    /// The buffered placeholder a call outside any block fills when it ends.
    pub(super) slot: Option<usize>,
    /// When the held text arrived.
    pub(super) arrival: u64,
}
impl Block {
    /// Adds a piece to the part's string member `name`. A `whole` answer collects the pieces until
    /// [`Self::complete`]; a streamed part is written before its next piece, so it keeps the record.
    pub(super) fn add(
        &mut self,
        owner: &mut Writer,
        event: Document,
        name: &'static str,
        value: usize,
        whole: bool,
    ) -> Result<()> {
        let doc = &mut self.document;
        let part = doc.root();
        if whole {
            return self.strings.append(owner, doc, part, name, (&event, value));
        }
        let target = match doc.member(part, name)? {
            Some(node) => node,
            None => doc.set(part, name, Value::Fragments)?,
        };
        move_absorbed(doc, event, value, target)
    }
    /// Completes the collected strings, before the part's document leaves the block.
    pub(super) fn complete(&mut self, owner: &mut Writer) -> Result<()> {
        self.strings.complete(owner, &mut self.document)
    }
    pub(super) fn tool_args(&mut self, owner: &mut Writer, event: &Document) -> Result<bool> {
        let arguments = self.arguments.take().ok_or(Error::Schema)?;
        self.complete(owner)?;
        let doc = &mut self.document;
        let incomplete = super::super::is(event, event.root(), "status", "incomplete")?;
        if doc.node(arguments)?.first.is_none() && !incomplete {
            return Ok(true);
        }
        let raw = encode::scratch(owner, |e| {
            let mut chars = doc.chars(arguments)?;
            while let Some(c) = chars.next_scalar()? {
                e.bytes(c.encode_utf8(&mut [0; 4]).as_bytes())?;
            }
            Ok(())
        })?;
        let parsed = doc
            .import_json(owner, raw)
            .and_then(|value| super::super::object(doc, value).map(|()| value));
        let value = match parsed {
            Err(error)
                if incomplete && (matches!(error, Error::Schema) || ck_provider::codec::json::not_json(&error)) =>
            {
                self.document = empty_part(owner, false)?;
                self.split = true;
                return Ok(false);
            }
            result => result?,
        };
        let call = doc.required(doc.root(), "functionCall")?;
        doc.rename(value, "args")?;
        doc.append(call, value)?;
        Ok(true)
    }
}

impl Egress {
    /// The parts array of the buffered candidate of `choice`.
    pub(super) fn parts(&mut self, choice: u64) -> Result<usize> {
        let slot = self.choice(choice, false)?;
        let candidate = self.choices[slot].node.ok_or(Error::Schema)?;
        let body = self.body.as_ref().ok_or(Error::Schema)?;
        body.required(body.required(candidate, "content")?, "parts")
    }

    pub(super) fn append_part(&mut self, choice: u64, document: Document, thought_first: bool) -> Result<()> {
        let parts = self.parts(choice)?;
        let body = self.body.as_mut().ok_or(Error::Schema)?;
        let part = body.absorb(document)?;
        body.append(parts, part)?;
        if thought_first {
            // Chat can close the answer block before the thought block, or read it first in JSON.
            let mut next = body.node(parts)?.first;
            while let Some(prior) = next.filter(|&node| node != part) {
                next = body.node(prior)?.next;
                if let Some(thought) = body.member(prior, "thought")?
                    && matches!(body.node(thought)?.value, Value::Bool(true))
                {
                    continue;
                }
                body.detach(parts, prior)?;
                body.append(parts, prior)?;
            }
        }
        Ok(())
    }

    /// A held delta must reach the stream before a delta in the other Chat block overtakes it.
    pub(super) fn write_chat_thought_transition(
        &mut self,
        owner: &mut Writer,
        block: usize,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        for other in 0..self.blocks.len() {
            if other != block
                && self.blocks[other].held
                && self.blocks[other].item == self.blocks[block].item
                && (self.blocks[other].chat_thought || self.blocks[block].chat_thought)
            {
                self.write_part(owner, other, output)?;
            }
        }
        Ok(())
    }
}
