use super::*;

impl Egress {
    /// Responses publishes summary, full text and ciphertext as separate canonical blocks.
    /// Messages holds them in one thinking block, which stays open until the item ends.
    pub(super) fn reasoning_start(&mut self, owner: &mut Writer, doc: &Document, x: usize) -> Result<()> {
        let Some(source) = doc.member(x, "source")? else {
            return Ok(());
        };
        if !is(doc, doc.root(), "kind", "reasoning")? || !is(doc, source, "protocol", "responses")? {
            return Ok(());
        }
        let item = local(doc, doc.required(x, "item_id")?)?;
        let mut body = mapped(owner, |e| e.bytes(br#"{"type":"thinking"}"#))?;
        block::text_fields(&mut body, "thinking")?;
        let index = self.blocks.push(Block {
            item,
            canonical: u64::MAX,
            index: 0,
            document: body,
            strings: Pieces::new(owner)?,
            open: true,
            started: false,
            tool: None,
            explicit_block: false,
            start_origin: None,
            text: None,
            responses_text: false,
            next_text: None,
        })?;
        let hash = self.responses_reasoning.hash(item.as_str());
        self.responses_reasoning.insert(owner, hash, index)
    }

    pub(super) fn reasoning_block(&self, doc: &Document, x: usize) -> Result<Option<usize>> {
        let Some(item) = doc.member(x, "item_id")? else {
            return Ok(None);
        };
        let item = local(doc, item)?;
        self.responses_reasoning
            .find(self.responses_reasoning.hash(item.as_str()), |index| {
                Ok(self.blocks[index].item == item)
            })
    }

    pub(super) fn reasoning_end(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        x: usize,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        if let Some(index) = self.reasoning_block(doc, x)? {
            if self.blocks[index].started {
                self.close_block(owner, index, None, output)?;
            } else {
                self.blocks[index].open = false;
            }
        }
        Ok(())
    }
}
