//! Media of a part: inline data in a native block, and a generated image that has no block.

use super::{
    Egress,
    part::{absorb, container, move_absorbed, take},
};
use ck_provider::codec::{
    Error, Result,
    document::{Document, Value},
};
use ck_stream::{ScratchLease, Writer};

impl Egress {
    pub(super) fn media_start(
        &mut self,
        owner: &mut Writer,
        event: Document,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let root = event.root();
        if !in_block(&event)? && super::super::is(&event, root, "kind", "image")? {
            self.open_part(owner, &event, output)?;
        }
        let mime = event.member(root, "mime")?;
        let block = self.block(&event)?;
        let entry = &mut self.blocks[block];
        let doc = &mut entry.document;
        let inline = container(doc, "inlineData")?;
        if let Some(mime) = mime {
            let offset = absorb(doc, event)?;
            take(doc, offset, mime, inline, "mimeType")?;
        }
        entry.media = Some(doc.set(inline, "data", Value::Base64Fragments)?);
        Ok(())
    }
    pub(super) fn data(&mut self, event: Document) -> Result<()> {
        let bytes = event.required(event.root(), "bytes")?;
        let block = self.block(&event)?;
        let entry = &mut self.blocks[block];
        let target = entry.media.ok_or(Error::Schema)?;
        move_absorbed(&mut entry.document, event, bytes, target)
    }
    /// Ends the part of an image outside any block; any other media ends with its block.
    pub(super) fn media_end(
        &mut self,
        owner: &mut Writer,
        event: &Document,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        if in_block(event)? {
            return Ok(());
        }
        // An image without a byte is no image.
        if event.unsigned(event.required(event.root(), "bytes")?)? == 0 {
            let block = self.block(event)?;
            self.blocks.swap_remove(block);
            return Ok(());
        }
        self.block_end(owner, event, output)
    }
}
fn in_block(event: &Document) -> Result<bool> {
    let x = event.required(event.root(), "x_ck")?;
    Ok(event.member(x, "block_index")?.is_some())
}
/// Whether media start `event` opens a preview of an image that is still being drawn.
pub(super) fn preview(event: &Document) -> Result<bool> {
    Ok(match event.member(event.root(), "attributes")? {
        Some(attributes) => event.member(attributes, "partial_image_index")?.is_some(),
        None => false,
    })
}
