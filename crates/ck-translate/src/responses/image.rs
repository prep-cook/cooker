// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/responses/image.rs (client side; the
// upstream side and the grammar both sides share stay in `ck_provider::codec::responses::image`)
use ck_provider::codec::{
    Error, Result,
    document::{Document, Value},
    media,
};

pub(super) struct Projection {
    pub id: usize,
    pub data: usize,
    pub item: usize,
    pub output_index: u64,
    pub partial: Option<u64>,
    next: u64,
    bytes: u64,
    pub closed: bool,
}

impl Projection {
    pub fn start(doc: &mut Document, event: usize, item: usize, output_index: u64) -> Result<Self> {
        if !super::is(doc, event, "kind", "image")? {
            return Err(Error::Unsupported);
        }
        let attributes = doc.required(event, "attributes")?;
        if !super::is(doc, attributes, "protocol", "responses")? || !super::is(doc, attributes, "field", "result")? {
            return Err(Error::Unsupported);
        }
        let partial = doc
            .member(attributes, "partial_image_index")?
            .map(|n| doc.unsigned(n))
            .transpose()?;
        let x = doc.required(event, "x_ck")?;
        let id = doc.required(x, "media_id")?;
        let data = doc.add(None, Value::Base64Fragments)?;
        if partial.is_none() {
            if doc.member(item, "result")?.is_some() {
                return Err(Error::Schema);
            }
            doc.rename(data, "result")?;
            doc.append(item, data)?;
        }
        Ok(Self {
            id,
            data,
            item,
            output_index,
            partial,
            next: 0,
            bytes: 0,
            closed: false,
        })
    }
    pub fn append(&mut self, doc: &mut Document, event: usize) -> Result<()> {
        if self.closed
            || doc.unsigned(doc.required(event, "index")?)? != self.next
            || doc.unsigned(doc.required(event, "offset")?)? != self.bytes
        {
            return Err(Error::Schema);
        }
        let data = doc.required(event, "bytes")?;
        let Value::String(text) = doc.node(data)?.value else {
            return Err(Error::Schema);
        };
        let mut count = 0;
        media::decode_base64(doc, text, |bytes| {
            count += bytes.len() as u64;
            Ok(())
        })?;
        doc.detach(event, data)?;
        doc.append(self.data, data)?;
        self.next = self.next.checked_add(1).ok_or(Error::Limit)?;
        self.bytes = self.bytes.checked_add(count).ok_or(Error::Limit)?;
        Ok(())
    }
    pub fn end(&mut self, doc: &Document, event: usize) -> Result<()> {
        if self.closed
            || doc.unsigned(doc.required(event, "bytes")?)? != self.bytes
            || !super::is(doc, event, "status", "completed")?
        {
            return Err(Error::Schema);
        }
        self.closed = true;
        Ok(())
    }
}
