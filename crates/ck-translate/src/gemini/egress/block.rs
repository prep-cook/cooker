//! An open part and the strings it collects.

use super::part::move_absorbed;
use ck_provider::codec::{
    Result,
    document::{Document, Value},
    event::LocalId,
    pieces::Pieces,
};
use ck_stream::Writer;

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
}
