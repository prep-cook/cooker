use super::super::HELD_BYTES;
use super::*;
use crate::codec::{document::Name, source::Span};

/// The message members that carry text, at their block's index, each with that block's kind.
pub(super) const TEXT_FIELDS: [(&str, &str); 3] = [
    ("content", "text"),
    ("reasoning_content", "thinking"),
    ("refusal", "refusal"),
];

impl State {
    pub(super) fn delta(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        _choice: usize,
        body: usize,
        position: usize,
        buffered: bool,
    ) -> Result<()> {
        if !matches!(doc.node(body)?.value, Value::Object) {
            return Err(Error::Schema);
        }
        // Streamed responses carry reasoning before the answer, so a buffered message opens its
        // reasoning block first whatever its member order.
        // ponytail: a `content` over 1,024 bytes that precedes `reasoning_content` is published,
        // and opens its block, while the body arrives (response_buffered.rs), before reasoning is
        // read. Agreeing there needs that text held to the message end or egress ordering.
        // Reasoning read before such an answer is published ahead of it (`reasoning_first`).
        let reasoning = if buffered {
            doc.member(body, "reasoning_content")?
        } else {
            None
        };
        if let Some(field) = reasoning
            && !self.choices[position].reasoning_first
        {
            self.body_field(owner, doc, field, position, buffered)?;
        }
        for field in doc.children(body)? {
            if Some(field) != reasoning {
                self.body_field(owner, doc, field, position, buffered)?;
            }
        }
        Ok(())
    }

    /// Publishes one member of a message or delta.
    fn body_field(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        field: usize,
        position: usize,
        buffered: bool,
    ) -> Result<()> {
        if buffered && self.finish_published(owner, doc, field)? {
            return Ok(());
        }
        let name = doc.node(field)?.name.ok_or(Error::Schema)?;
        if doc.name_is(name, "audio")?
            && matches!(doc.node(field)?.value, Value::Object)
            && self.media_value(owner, doc, field, self.scope(position), "audio")?
        {
            return Ok(());
        }
        if !matches!(doc.node(field)?.value, Value::Null) {
            self.publish_audio(owner, position)?;
        }
        if doc.name_is(name, "images")?
            || (doc.name_is(name, "content")? && matches!(doc.node(field)?.value, Value::Array))
        {
            let name = if doc.name_is(name, "images")? {
                "images"
            } else {
                "content"
            };
            self.array_field(owner, doc, field, position, name)?;
            return Ok(());
        }
        if doc.name_is(name, "annotations")? && matches!(doc.node(field)?.value, Value::Array) {
            self.annotations(owner, doc, field, position)?;
            return Ok(());
        }
        if doc.name_is(name, "tool_calls")? {
            self.tool_calls(owner, doc, field, position, buffered)?;
            return Ok(());
        }
        if doc.name_is(name, "function_call")? {
            self.legacy_tool(owner, doc, field, position)?;
            return Ok(());
        }
        let mut known = false;
        for key in [
            "role",
            "content",
            "reasoning_content",
            "refusal",
            "audio",
            "annotations",
        ] {
            known |= doc.name_is(name, key)?;
        }
        if !known {
            self.unknown_field(owner, doc, field, position)?;
            return Ok(());
        }
        self.scalar_field(owner, doc, field, name, position, buffered)
    }

    /// Publishes a buffered message's complete `reasoning_content` before ingress starts
    /// publishing a long answer field, so the thinking block opens first as it does when
    /// streamed. Reasoning still to come, or without text, waits for the message end.
    pub(super) fn reasoning_first(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        message: usize,
        position: usize,
    ) -> Result<()> {
        if self.choices[position].reasoning_first {
            return Ok(());
        }
        let Some(field) = doc.member(message, "reasoning_content")? else {
            return Ok(());
        };
        if !matches!(doc.node(field)?.value, Value::String(_)) || doc.chars(field)?.next_scalar()?.is_none() {
            return Ok(());
        }
        let name = doc.node(field)?.name.ok_or(Error::Schema)?;
        self.scalar_field(owner, doc, field, name, position, true)?;
        self.choices[position].reasoning_first = true;
        Ok(())
    }

    fn tool_calls(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        field: usize,
        position: usize,
        buffered: bool,
    ) -> Result<()> {
        // Some OpenAI-compatible upstreams send `"tool_calls":null` for a message without calls.
        if matches!(doc.node(field)?.value, Value::Null) {
            return Ok(());
        }
        if !matches!(doc.node(field)?.value, Value::Array) {
            return Err(Error::Schema);
        }
        if doc.node(field)?.first.is_none() {
            self.empty_array(owner, position, "tool_calls")?;
        }
        for (index, call) in doc.children(field)?.enumerate() {
            self.tool(
                owner,
                doc,
                call,
                position,
                if buffered { Some(index as u64) } else { None },
                None,
            )?;
        }
        Ok(())
    }

    /// Publishes an empty delta that carries an unmapped member as provenance.
    fn unknown_field(&mut self, owner: &mut Writer, doc: &Document, field: usize, position: usize) -> Result<()> {
        self.emitter.emit(
            owner,
            Kind::Chunk,
            self.scope(position),
            |e| {
                base(self.base.as_ref().ok_or(Error::Schema)?, e)?;
                e.bytes(b",\"choices\":[{\"index\":")?;
                e.unsigned(self.choices[position].index)?;
                e.bytes(b",\"delta\":{},\"finish_reason\":null}]")
            },
            |e| super::super::provenance::one(doc, field, e),
        )?;
        Ok(())
    }

    /// Publishes a role, text, reasoning, refusal or unconsumed media member, opening its block
    /// once. Long text of a buffered message that was not published while it arrived, as when the
    /// choice's `index` follows the message, is split into pieces of the same size here.
    fn scalar_field(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        field: usize,
        name: Name,
        position: usize,
        buffered: bool,
    ) -> Result<()> {
        let mut scope = self.scope(position);
        for (block, (key, _)) in TEXT_FIELDS.into_iter().enumerate() {
            if doc.name_is(name, key)? && !matches!(doc.node(field)?.value, Value::Null) {
                if !matches!(
                    doc.node(field)?.value,
                    Value::String(_) | Value::Text(_) | Value::Fragments
                ) {
                    return Err(Error::Schema);
                }
                scope = self.text_block(owner, position, block)?;
                if buffered && input_bytes(doc, field)? > HELD_BYTES {
                    return self.text_pieces(owner, doc, field, position, scope, key);
                }
            }
        }
        self.member_chunk(owner, position, scope, |e| {
            doc.write_name(name, e)?;
            e.bytes(b":")?;
            doc.write(field, e)
        })
    }

    /// Publishes the strings of `text`, the value of text field `field`, in pieces that end at
    /// the first character boundary after `HELD_BYTES` of input.
    fn text_pieces(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        text: usize,
        position: usize,
        scope: Scope,
        field: &str,
    ) -> Result<()> {
        let string = match doc.node(text)?.value {
            Value::String(string) => string,
            Value::Fragments => {
                for part in doc.children(text)? {
                    self.text_pieces(owner, doc, part, position, scope, field)?;
                }
                return Ok(());
            }
            _ => return Err(Error::Schema),
        };
        let source = doc.source(string)?;
        let mut chars = json::Decoded::new(source, string.span)?;
        loop {
            let start = chars.offset();
            while chars.offset() - start < HELD_BYTES && chars.next_scalar()?.is_some() {}
            let span = Span {
                start,
                end: chars.offset(),
            };
            if span.is_empty() {
                return Ok(());
            }
            self.text_chunk(owner, position, scope, field, source, span)?;
        }
    }

    /// Publishes `span`, string contents of `source`, as one chunk of text field `field`.
    pub(super) fn text_chunk(
        &mut self,
        owner: &mut Writer,
        position: usize,
        scope: Scope,
        field: &str,
        source: &Source,
        span: Span,
    ) -> Result<()> {
        self.member_chunk(owner, position, scope, |e| {
            e.string(field)?;
            e.bytes(b":\"")?;
            json::Decoded::fragment(source, span)?.text(|text| e.escaped(text))?;
            e.bytes(b"\"")
        })
    }

    /// The scope of block `block`, the position of its field in `TEXT_FIELDS`, which its first
    /// use opens.
    pub(super) fn text_block(&mut self, owner: &mut Writer, position: usize, block: usize) -> Result<Scope> {
        let mut scope = self.scope(position);
        scope.block_index = Some(block as u64);
        if !self.choices[position].blocks[block] {
            self.emitter.emit(
                owner,
                Kind::BlockStart,
                scope,
                |e| {
                    e.bytes(b",\"kind\":")?;
                    e.string(TEXT_FIELDS[block].1)
                },
                |_| Ok(()),
            )?;
            self.choices[position].blocks[block] = true;
        }
        Ok(scope)
    }

    /// Publishes a chunk whose delta holds the one member that `member` writes.
    fn member_chunk(
        &mut self,
        owner: &mut Writer,
        position: usize,
        scope: Scope,
        member: impl Fn(&mut Encoder<'_, '_>) -> Result<()>,
    ) -> Result<()> {
        self.emitter.emit(
            owner,
            Kind::Chunk,
            scope,
            |e| {
                base(self.base.as_ref().ok_or(Error::Schema)?, e)?;
                e.bytes(b",\"choices\":[{\"index\":")?;
                e.unsigned(self.choices[position].index)?;
                e.bytes(b",\"delta\":{")?;
                member(e)?;
                e.bytes(b"},\"finish_reason\":null}]")
            },
            |_| Ok(()),
        )?;
        Ok(())
    }
}

/// The input that the strings of a text value take, their quotes included.
fn input_bytes(doc: &Document, text: usize) -> Result<u64> {
    match doc.node(text)?.value {
        Value::String(string) => Ok(string.span.len()),
        Value::Fragments => doc.children(text)?.map(|part| input_bytes(doc, part)).sum(),
        _ => Ok(0),
    }
}
