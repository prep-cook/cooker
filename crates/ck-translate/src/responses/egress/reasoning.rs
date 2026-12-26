//! The message items of sources without native items: each waits until it has something to show,
//! and reasoning is split out of it into its own item.
use super::*;

impl<F: FnMut(&'static str, u64)> Egress<F> {
    /// Announces the pending message item when event `kind` gives it something to show ([`says`]).
    pub(super) fn announce_for(
        &mut self,
        owner: &mut Writer,
        (kind, node, item): (Kind, usize, usize),
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        if self.pending == Some(item) && says(&self.document, kind, node)? {
            self.announce(owner, output)?;
        }
        Ok(())
    }

    /// Publishes `response.output_item.added` for the pending message item.
    pub(super) fn announce(
        &mut self,
        owner: &mut Writer,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let Some(item) = self.pending.take() else {
            return Ok(());
        };
        let doc = &mut self.document;
        // The item may hold a signature that is still arriving.
        self.strings.complete(owner, doc)?;
        let index = position(doc, item)?;
        // Parts that waited with the item follow its added event.
        let content = doc.required(item, "content")?;
        let waiting: Vec<usize> = doc.children(content)?.collect();
        for &part in &waiting {
            doc.detach(content, part)?;
        }
        let payload = encode::scratch(owner, |e| {
            e.bytes(b",\"output_index\":")?;
            e.unsigned(index)?;
            e.bytes(b",\"item\":")?;
            write_item(doc, item, e)
        })?;
        self.emit(
            owner,
            "response.output_item.added",
            |e| write_lease(&payload, e),
            output,
        )?;
        for part in waiting {
            self.document.append(content, part)?;
            self.part_added(owner, (item, index), (part, false), output)?;
        }
        Ok(())
    }

    /// Publishes the added event of `part`, the last of its item's content or summary parts.
    pub(super) fn part_added(
        &mut self,
        owner: &mut Writer,
        (item, index): (usize, u64),
        (part, summary): (usize, bool),
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let doc = &self.document;
        let parts = doc.required(item, if summary { "summary" } else { "content" })?;
        let payload = encode::scratch(owner, |e| {
            item_fields(doc, item, index, e)?;
            e.bytes(if summary {
                b",\"summary_index\":"
            } else {
                b",\"content_index\":"
            })?;
            e.unsigned(native_index(
                doc,
                part,
                if summary { "summary_index" } else { "content_index" },
                doc.children(parts)?.count() as u64 - 1,
            )?)?;
            e.bytes(b",\"part\":")?;
            write_part(doc, part, e)
        })?;
        self.emit(
            owner,
            if summary {
                "response.reasoning_summary_part.added"
            } else {
                "response.content_part.added"
            },
            |e| write_lease(&payload, e),
            output,
        )
    }

    /// Splits reasoning block `at` out of its message item into its own reasoning item, which
    /// takes the block's later records.
    pub(super) fn reasoning_item(
        &mut self,
        owner: &mut Writer,
        at: At,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<(usize, u64)> {
        let (item, index) = self.add_reasoning(owner, at, output)?;
        self.document.bind_origin(item, at.x, Some(REASONING_ITEM))?;
        Ok((item, index))
    }

    /// Moves the signature of the unannounced message of `at`, if it holds one, to a completed
    /// reasoning item: the message has nothing to show, and the client would get an empty part only
    /// to keep the signature. `mark` says which call it signs, if it signs one.
    pub(super) fn signature_item(
        &mut self,
        owner: &mut Writer,
        at: At,
        mark: Option<&'static str>,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let Some(signature) = self.document.member(at.item, "encrypted_content")? else {
            return Ok(());
        };
        let (item, index) = self.add_reasoning(owner, at, output)?;
        let doc = &mut self.document;
        if let Some(mark) = mark {
            doc.set(item, "encrypted_content", Value::Text(mark))?;
        }
        append_fragment(doc, item, "encrypted_content", signature)?;
        doc.set(item, "status", Value::Text("completed"))?;
        let payload = encode::scratch(owner, |e| {
            e.bytes(b",\"output_index\":")?;
            e.unsigned(index)?;
            e.bytes(b",\"item\":")?;
            write_item(doc, item, e)
        })?;
        self.emit(owner, "response.output_item.done", |e| write_lease(&payload, e), output)
    }

    /// Appends a reasoning item for block `at`, placed before a message that has not been
    /// announced yet, and publishes its added event.
    fn add_reasoning(
        &mut self,
        owner: &mut Writer,
        at: At,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<(usize, u64)> {
        let doc = &mut self.document;
        let output_node = doc.required(doc.root(), "output")?;
        let message = doc.required(at.item, "id")?;
        let block = doc.unsigned(doc.required(at.x, "block_index")?)?;
        let lease = encode::scratch(owner, |e| {
            e.bytes(b"\"")?;
            doc.write_contents(message, e)?;
            e.bytes(b"_r")?;
            e.unsigned(block)?;
            e.bytes(b"\"")
        })?;
        let id = doc.import_json(owner, lease)?;
        let item = doc.add(None, Value::Object)?;
        doc.append(output_node, item)?;
        doc.rename(id, "id")?;
        doc.append(item, id)?;
        doc.set(item, "type", Value::Text("reasoning"))?;
        doc.set(item, "status", Value::Text("in_progress"))?;
        doc.set(item, "summary", Value::Array)?;
        if self.pending == Some(at.item) {
            doc.detach(output_node, at.item)?;
            doc.append(output_node, at.item)?;
        }
        let index = position(doc, item)?;
        let payload = encode::scratch(owner, |e| {
            e.bytes(b",\"output_index\":")?;
            e.unsigned(index)?;
            e.bytes(b",\"item\":")?;
            write_item(doc, item, e)
        })?;
        self.emit(
            owner,
            "response.output_item.added",
            |e| write_lease(&payload, e),
            output,
        )?;
        Ok((item, index))
    }
}

/// Whether event `node` gives its message item something to show. A call or reasoning split
/// out of it, a dropped redacted block, the block of a call or of a signature alone and a text or
/// refusal part that is still empty do not; Responses egress refuses media inside a message
/// item.
fn says(doc: &Document, kind: Kind, node: usize) -> Result<bool> {
    Ok(match kind {
        Kind::BlockStart => {
            !reasoning(doc, node)?
                && !redacted(doc, node)?
                && !call_only(doc, node)?
                && !is(doc, node, "kind", "text")?
                && !is(doc, node, "kind", "refusal")?
        }
        Kind::Annotation => true,
        _ => false,
    })
}

/// Whether Chat chunk `doc` carries text, a refusal or logprobs.
pub(super) fn delta_says(doc: &Document) -> Result<bool> {
    let Some(choice) = doc.node(doc.required(doc.root(), "choices")?)?.first else {
        return Ok(false);
    };
    if let Some(logprobs) = doc.member(choice, "logprobs")?
        && !matches!(doc.node(logprobs)?.value, Value::Null)
    {
        for name in ["content", "refusal"] {
            if let Some(list) = doc.member(logprobs, name)?
                && doc.node(list)?.first.is_some()
            {
                return Ok(true);
            }
        }
    }
    let delta = doc.required(choice, "delta")?;
    for name in ["content", "refusal"] {
        if let Some(value) = doc.member(delta, name)?
            && !matches!(doc.node(value)?.value, Value::Null)
            && !doc.string_is(value, "")?
        {
            return Ok(true);
        }
    }
    Ok(false)
}
