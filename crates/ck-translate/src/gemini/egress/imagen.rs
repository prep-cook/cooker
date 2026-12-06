//! Source: 546ca49d `crates/ck-exec/src/vertex.rs::generate` (native predict envelope).
use ck_provider::codec::{
    Error, Result,
    document::{Document, Value, pending::Pending},
    encode::Encoder,
    gemini::response::{IMAGEN_DOCUMENT, IMAGEN_DOCUMENT_LIMIT, IMAGEN_MEDIA_ID},
    media,
};
use ck_stream::Writer;

pub(super) fn is_start(event: &Document) -> Result<bool> {
    let root = event.root();
    Ok(ck_provider::boundary::is(event, root, "mime", IMAGEN_DOCUMENT)?
        && ck_provider::boundary::is(event, root, "kind", "document")?
        && has_id(event)?)
}

fn has_id(event: &Document) -> Result<bool> {
    ck_provider::boundary::is(
        event,
        event.required(event.root(), "x_ck")?,
        "media_id",
        IMAGEN_MEDIA_ID,
    )
}

/// Decode the canonical document records back to the one native JSON entity. No
/// candidate, response ID, image conversion or usage fields are invented here.
pub(super) struct Body {
    pending: Pending,
    complete: bool,
}

impl Body {
    pub(super) fn new(owner: &mut Writer) -> Result<Self> {
        Ok(Self {
            pending: Pending::new(owner, IMAGEN_DOCUMENT_LIMIT)?,
            complete: false,
        })
    }

    pub(super) fn advance(&mut self, owner: &mut Writer, event: &Document) -> Result<()> {
        if self.complete || !has_id(event)? {
            return Err(Error::Schema);
        }
        let Value::String(text) = event.node(event.required(event.root(), "bytes")?)?.value else {
            return Err(Error::Schema);
        };
        // Feed the parser in bounded pieces instead of one byte at a time (the decoder
        // calls back for each base64 quantum). Each record carries fewer than 50 KiB.
        let mut chunk = [0; 49_152];
        let mut end = 0;
        media::decode_base64(event, text, |bytes| {
            let next = end + bytes.len();
            chunk
                .get_mut(end..next)
                .ok_or(Error::EventTooLarge)?
                .copy_from_slice(bytes);
            end = next;
            Ok(())
        })?;
        self.pending.advance(owner, &chunk[..end])
    }

    pub(super) fn finish(&mut self, event: &Document) -> Result<()> {
        if self.complete || !has_id(event)? {
            return Err(Error::Schema);
        }
        self.pending.finish()?;
        self.complete = true;
        Ok(())
    }

    pub(super) fn write(&self, alias: Option<&str>, e: &mut Encoder<'_, '_>) -> Result<()> {
        if !self.complete {
            return Err(Error::Truncated);
        }
        let doc = &self.pending.document;
        let root = doc.root();
        let Some((alias, model)) = alias.zip(doc.member(root, "modelVersion")?) else {
            return doc.write(root, e);
        };
        e.bytes(b"{")?;
        for (i, node) in doc.children(root)?.enumerate() {
            if i != 0 {
                e.bytes(b",")?;
            }
            doc.write_name(doc.node(node)?.name.ok_or(Error::Schema)?, e)?;
            e.bytes(b":")?;
            if node == model {
                e.string(alias)?;
            } else {
                doc.write(node, e)?;
            }
        }
        e.bytes(b"}")
    }
}
