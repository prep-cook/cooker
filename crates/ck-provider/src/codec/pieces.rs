//! The strings of an answer whose pieces arrive in records of their own, and the members whose
//! later value replaces the earlier one.

use super::{
    Error, Result,
    document::{Document, Value},
    encode::{self, Encoder},
    json::Decoded,
    source::Source,
    table::Table,
};
use crate::boundary::mapped;
use ck_stream::{FRAME_BYTES, Writer};

/// Strings and replaced members that are still arriving. The pieces of a string share frames and
/// leave no record behind, and a replaced value is dropped, so what an answer holds follows its
/// bytes and not the number of its records. Neither is in its document until [`Self::complete`]:
/// call that before the document is read, moved or edited there.
pub struct Pieces {
    strings: Table<Open>,
    /// Nodes that take a value, each with the latest one.
    latest: Table<(usize, Document)>,
}

struct Open {
    /// The node of the document that takes the string.
    node: usize,
    /// The JSON text from its opening quote on.
    text: Source,
}

impl Pieces {
    pub fn new(owner: &mut Writer) -> Result<Self> {
        Ok(Self {
            strings: Table::new(owner)?,
            latest: Table::new(owner)?,
        })
    }

    /// Adds string `value` of the record `event` to the end of string `node` of `doc`.
    pub fn add(
        &mut self,
        owner: &mut Writer,
        doc: &mut Document,
        node: usize,
        (event, value): (&Document, usize),
    ) -> Result<()> {
        doc.fragments(node)?;
        if event.string_is(value, "")? {
            return Ok(());
        }
        let at = match self.strings.iter().position(|open| open.node == node) {
            Some(at) => at,
            None => {
                let mut text = Source::new(owner)?;
                text.push_bytes(owner, b"\"")?;
                self.strings.push(Open { node, text })?
            }
        };
        let text = &mut self.strings[at].text;
        let mut push = |bytes: &[u8]| text.push_bytes(owner, bytes).map(drop);
        match event.node(value)?.value {
            Value::String(t) => {
                let decoded = Decoded::new(event.source(t)?, t.span)?;
                decoded.text(|run| encode::escape(run.as_bytes(), &mut push))
            }
            Value::Text(run) => encode::escape(run.as_bytes(), push),
            _ => Err(Error::Schema),
        }
    }

    /// [`Self::add`] to member `name` of `parent`, which it makes when absent.
    pub fn append(
        &mut self,
        owner: &mut Writer,
        doc: &mut Document,
        parent: usize,
        name: &'static str,
        piece: (&Document, usize),
    ) -> Result<()> {
        let node = match doc.member(parent, name)? {
            Some(node) => node,
            None => doc.set(parent, name, Value::Fragments)?,
        };
        self.add(owner, doc, node, piece)
    }

    /// Makes the JSON that `value` writes the value of `node`, in place of an earlier one.
    pub fn replace(
        &mut self,
        owner: &mut Writer,
        node: usize,
        value: impl Fn(&mut Encoder<'_, '_>) -> Result<()>,
    ) -> Result<()> {
        let value = mapped(owner, value)?;
        match self.latest.iter_mut().find(|(held, _)| *held == node) {
            Some((_, held)) => *held = value,
            None => {
                self.latest.push((node, value))?;
            }
        }
        Ok(())
    }

    /// Gives `doc` its strings, which later pieces follow, and its latest values. A string of
    /// less than a frame is copied into only the room it needs, so many short ones do not hold a
    /// frame each; a longer one stays where it was collected.
    pub fn complete(&mut self, owner: &mut Writer, doc: &mut Document) -> Result<()> {
        while let Some(last) = self.latest.len().checked_sub(1) {
            let (node, value) = self.latest.swap_remove(last);
            let value = doc.absorb(value)?;
            doc.transplant(node, value)?;
        }
        while let Some(last) = self.strings.len().checked_sub(1) {
            let Open { node, mut text } = self.strings.swap_remove(last);
            text.push_bytes(owner, b"\"")?;
            let len = text.len();
            let string = if len < FRAME_BYTES as u64 {
                mapped(owner, |e| e.span(&text, text.whole()))?
            } else {
                Document::parse(owner, text, len)?
            };
            let string = doc.absorb(string)?;
            doc.append(node, string)?;
        }
        Ok(())
    }
}
