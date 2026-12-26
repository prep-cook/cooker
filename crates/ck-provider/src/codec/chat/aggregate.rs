use super::response::{exact, indexed, matching_member};
use crate::codec::{
    Error, Result,
    document::{Document, Name, Value},
    pieces::Pieces,
};
use ck_stream::Writer;

/// Merges `chunk` into `answer`. Only a chunk that says something new is absorbed: the pieces of
/// strings the answer already has and its later usage go to `pieces`, and members that repeat the
/// answer are dropped, so a long answer does not hold its chunks.
pub(super) fn fold(owner: &mut Writer, answer: &mut Document, pieces: &mut Pieces, mut chunk: Document) -> Result<()> {
    let (held, root) = (answer.root(), chunk.root());
    let choices = chunk.required(root, "choices")?;
    // The answer keeps its own object type.
    chunk.remove(root, "object")?;
    // Some servers date every chunk.
    if let (Some(_), Some(created)) = (answer.member(held, "created")?, chunk.member(root, "created")?)
        && let Ok(created) = chunk.unsigned(created)
    {
        answer.set(held, "created", Value::Unsigned(created))?;
        chunk.remove(root, "created")?;
    }
    let held_choices = answer.required(held, "choices")?;
    let mut known = Known {
        owner,
        answer,
        pieces,
        chunk: &mut chunk,
    };
    known.elements(held_choices, choices, false)?;
    known.members(held, root, false)?;
    if chunk.node(choices)?.first.is_none() && chunk.children(root)?.all(|field| field == choices) {
        return Ok(());
    }
    let incoming = answer.absorb(chunk)?;
    aggregate_chunk(answer, incoming)
}

/// Takes out of `chunk` what `answer` can have without the chunk's record.
struct Known<'a> {
    owner: &'a mut Writer,
    answer: &'a mut Document,
    pieces: &'a mut Pieces,
    chunk: &'a mut Document,
}

impl Known<'_> {
    /// The choices in `list`, or its tool `calls`, matched by `index` with those the answer has in
    /// `held`.
    fn elements(&mut self, held: usize, list: usize, calls: bool) -> Result<()> {
        let mut next = self.chunk.node(list)?.first;
        while let Some(element) = next {
            next = self.chunk.node(element)?.next;
            let index = self.chunk.unsigned(self.chunk.required(element, "index")?)?;
            let Some(held) = indexed(self.answer, held, index)? else {
                continue;
            };
            if !calls
                && let Some(message) = self.answer.member(held, "message")?
                && let Some(delta) = self.chunk.member(element, "delta")?
            {
                self.members(message, delta, true)?;
                if self.chunk.node(delta)?.first.is_none() {
                    self.chunk.detach(element, delta)?;
                }
            }
            self.members(held, element, calls)?;
            // Only its index is left.
            if self.chunk.children(element)?.count() == 1 {
                self.chunk.detach(list, element)?;
            }
        }
        Ok(())
    }

    /// The members of `object`, whose counterpart in the answer is `held`. An `index` stays: the
    /// merge finds the element by it. `calls` tells whether [`merge_delta`] merges the object, and
    /// so its `tool_calls` by index; those of the chunk itself or of a choice are a plain array.
    fn members(&mut self, held: usize, object: usize, calls: bool) -> Result<()> {
        let mut next = self.chunk.node(object)?.first;
        while let Some(field) = next {
            let node = self.chunk.node(field)?;
            next = node.next;
            let name = node.name.ok_or(Error::Schema)?;
            if !self.chunk.name_is(name, "index")?
                && let Some(held) = matching_member(self.answer, held, self.chunk, field)?
                && self.takes(held, field, name, calls)?
            {
                self.chunk.detach(object, field)?;
            }
        }
        Ok(())
    }

    /// Whether nothing of member `field` is left to merge into `held`, by the rules of
    /// [`merge_field`], or of [`merge_delta`] with `calls`.
    fn takes(&mut self, held: usize, field: usize, name: Name, calls: bool) -> Result<bool> {
        // A later usage replaces the earlier one whole.
        if self.chunk.name_is(name, "usage")? {
            let chunk = &*self.chunk;
            self.pieces.replace(self.owner, held, |e| chunk.write(field, e))?;
            return Ok(true);
        }
        let (old, new) = (self.answer.node(held)?.value, self.chunk.node(field)?.value);
        if matches!(old, Value::String(_) | Value::Text(_) | Value::Fragments) && in_pieces(self.chunk, name)? {
            if matches!(new, Value::String(_) | Value::Text(_)) {
                let piece = (&*self.chunk, field);
                self.pieces.add(self.owner, self.answer, held, piece)?;
                return Ok(true);
            }
            return Ok(matches!(new, Value::Null));
        }
        match (old, new) {
            (Value::Object, Value::Object) => self.members(held, field, true)?,
            (Value::Array, Value::Array) if calls && self.chunk.name_is(name, "tool_calls")? => {
                self.elements(held, field, true)?
            }
            // An empty array adds nothing. The merge itself reads `choices`, so that one stays.
            (Value::Array, Value::Array) if self.chunk.node(field)?.first.is_none() => {
                return Ok(!self.chunk.name_is(name, "choices")?);
            }
            _ if scalar(old) && scalar(new) => return exact(self.answer, held, self.chunk, field, 0),
            // Other arrays and media grow by an equal value too.
            _ => return Ok(false),
        }
        Ok(self.chunk.node(field)?.first.is_none())
    }
}

fn aggregate_chunk(doc: &mut Document, incoming: usize) -> Result<()> {
    let target = doc.root();
    let choices = doc.required(incoming, "choices")?;
    let output_choices = doc.required(target, "choices")?;
    let mut next = doc.node(choices)?.first;
    while let Some(choice) = next {
        next = doc.node(choice)?.next;
        let index = doc.unsigned(doc.required(choice, "index")?)?;
        let mut existing = None;
        for candidate in doc.children(output_choices)? {
            if doc.unsigned(doc.required(candidate, "index")?)? == index {
                existing = Some(candidate);
                break;
            }
        }
        let output = if let Some(existing) = existing {
            existing
        } else {
            let output = doc.add(None, Value::Object)?;
            doc.append(output_choices, output)?;
            doc.set(output, "index", Value::Unsigned(index))?;
            doc.set(output, "message", Value::Object)?;
            doc.set(output, "finish_reason", Value::Null)?;
            output
        };
        if let Some(delta) = doc.member(choice, "delta")? {
            let message = doc.required(output, "message")?;
            merge_delta(doc, message, delta)?;
        }
        while let Some(field) = doc.node(choice)?.first {
            doc.detach(choice, field)?;
            let name = doc.node(field)?.name.ok_or(Error::Schema)?;
            if doc.name_is(name, "index")? || doc.name_is(name, "delta")? {
                continue;
            }
            if doc.name_is(name, "finish_reason")? && matches!(doc.node(field)?.value, Value::Null) {
                continue;
            }
            merge_field(doc, output, field)?;
        }
    }
    while let Some(field) = doc.node(incoming)?.first {
        doc.detach(incoming, field)?;
        let name = doc.node(field)?.name.ok_or(Error::Schema)?;
        if doc.name_is(name, "choices")? || doc.name_is(name, "object")? {
            continue;
        }
        merge_field(doc, target, field)?;
    }
    Ok(())
}
pub(super) fn merge_delta(doc: &mut Document, target: usize, incoming: usize) -> Result<()> {
    while let Some(field) = doc.node(incoming)?.first {
        doc.detach(incoming, field)?;
        let name = doc.node(field)?.name.ok_or(Error::Schema)?;
        if doc.name_is(name, "tool_calls")? {
            let calls = match doc.member(target, "tool_calls")? {
                Some(c) => c,
                None => doc.set(target, "tool_calls", Value::Array)?,
            };
            while let Some(call) = doc.node(field)?.first {
                doc.detach(field, call)?;
                let index = doc.unsigned(doc.required(call, "index")?)?;
                let mut existing = None;
                for c in doc.children(calls)? {
                    if doc.unsigned(doc.required(c, "index")?)? == index {
                        existing = Some(c);
                        break;
                    }
                }
                if let Some(existing) = existing {
                    merge_delta(doc, existing, call)?;
                } else {
                    doc.append(calls, call)?;
                }
            }
        } else {
            merge_field(doc, target, field)?;
        }
    }
    Ok(())
}
fn merge_field(doc: &mut Document, parent: usize, incoming: usize) -> Result<()> {
    let name = doc.node(incoming)?.name.ok_or(Error::Schema)?;
    let mut existing = None;
    for candidate in doc.children(parent)? {
        if doc.names_equal(name, doc.node(candidate)?.name.ok_or(Error::Schema)?)? {
            existing = Some(candidate);
            break;
        }
    }
    let Some(existing) = existing else {
        return doc.append(parent, incoming);
    };
    if doc.name_is(name, "usage")? {
        return doc.transplant(existing, incoming);
    }
    let a = doc.node(existing)?.value;
    let b = doc.node(incoming)?.value;
    if matches!(a, Value::Object) && matches!(b, Value::Object) {
        return merge_delta(doc, existing, incoming);
    }
    if (matches!(a, Value::Array) && matches!(b, Value::Array))
        || (matches!(a, Value::Base64Fragments) && matches!(b, Value::Base64Fragments))
    {
        while let Some(child) = doc.node(incoming)?.first {
            doc.detach(incoming, child)?;
            doc.append(existing, child)?;
        }
        return Ok(());
    }
    if in_pieces(doc, name)? && matches!(a, Value::String(_) | Value::Text(_) | Value::Fragments) {
        if matches!(b, Value::Null) {
            return Ok(());
        }
        if !matches!(b, Value::String(_) | Value::Text(_)) {
            return Err(Error::Schema);
        }
        doc.fragments(existing)?;
        return doc.append(existing, incoming);
    }
    doc.transplant(existing, incoming)
}

fn scalar(value: Value) -> bool {
    matches!(
        value,
        Value::String(_)
            | Value::Text(_)
            | Value::Id(_)
            | Value::Number(_)
            | Value::Unsigned(_)
            | Value::Bool(_)
            | Value::Null
    )
}

/// Whether a string member `name` arrives in pieces; any other is replaced by a later one.
fn in_pieces(doc: &Document, name: Name) -> Result<bool> {
    for key in [
        "content",
        "reasoning_content",
        "refusal",
        "arguments",
        "input",
        "data",
        "transcript",
    ] {
        if doc.name_is(name, key)? {
            return Ok(true);
        }
    }
    Ok(false)
}
