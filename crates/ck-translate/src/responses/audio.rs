// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/responses/audio.rs (client side; the
// upstream side and the grammar both sides share stay in `ck_provider::codec::responses::audio`)
use super::{is, response::append_fragment};
use ck_provider::codec::{
    Error, Result,
    document::{Document, Value},
    media::{self},
};

pub(super) struct Projection {
    pub id: usize,
    pub audio: usize,
    data: Option<usize>,
    next: u64,
    bytes: u64,
    pub closed: bool,
    pub transcript_done: bool,
}

impl Projection {
    pub fn start(doc: &mut Document, event: usize) -> Result<Self> {
        let x = doc.required(event, "x_ck")?;
        let id = doc.required(x, "media_id")?;
        let audio = doc.add(None, Value::Object)?;
        let attributes = doc.member(event, "attributes")?;
        let native = match attributes {
            Some(a) => is(doc, a, "protocol", "responses")? && is(doc, a, "field", "audio")?,
            None => false,
        };
        let data_present = if native {
            let attrs = attributes.ok_or(Error::Schema)?;
            matches!(doc.node(doc.required(attrs, "data_present")?)?.value, Value::Bool(true))
        } else {
            true
        };
        if native {
            let attrs = doc.required(attributes.ok_or(Error::Schema)?, "native")?;
            super::merge(doc, audio, attrs)?;
            doc.rename(audio, "audio")?;
            doc.append(doc.root(), audio)?;
        } else {
            let carrier = match doc.member(doc.root(), "x_ck_opaque")? {
                Some(n) => n,
                None => doc.set(doc.root(), "x_ck_opaque", Value::Array)?,
            };
            doc.set(audio, "type", Value::Text("response.audio"))?;
            doc.append(carrier, audio)?;
            if let Some(mime) = doc.member(event, "mime")? {
                let value = doc.node(mime)?.value;
                doc.set(audio, "mime_type", value)?;
            }
            if let Some(attrs) = attributes {
                doc.detach(event, attrs)?;
                doc.rename(attrs, "attributes")?;
                doc.append(audio, attrs)?;
            }
        }
        let data = if data_present {
            Some(doc.set(audio, "data", Value::Base64Fragments)?)
        } else {
            None
        };
        Ok(Self {
            id,
            audio,
            data,
            next: 0,
            bytes: 0,
            closed: false,
            transcript_done: false,
        })
    }
    pub fn append(&mut self, doc: &mut Document, event: usize) -> Result<()> {
        if self.closed
            || doc.unsigned(doc.required(event, "index")?)? != self.next
            || doc.unsigned(doc.required(event, "offset")?)? != self.bytes
        {
            return Err(Error::Schema);
        }
        let value = doc.required(event, "bytes")?;
        let Value::String(text) = doc.node(value)?.value else {
            return Err(Error::Schema);
        };
        let mut bytes = 0;
        media::decode_base64(doc, text, |part| {
            bytes += part.len() as u64;
            Ok(())
        })?;
        doc.detach(event, value)?;
        let data = match self.data {
            Some(data) => data,
            None => {
                let data = doc.set(self.audio, "data", Value::Base64Fragments)?;
                self.data = Some(data);
                data
            }
        };
        doc.append(data, value)?;
        self.next = self.next.checked_add(1).ok_or(Error::Limit)?;
        self.bytes = self.bytes.checked_add(bytes).ok_or(Error::Limit)?;
        Ok(())
    }
    pub fn transcript(&mut self, doc: &mut Document, event: usize) -> Result<()> {
        if self.closed || self.transcript_done {
            return Err(Error::Schema);
        }
        let text = doc.required(event, "text")?;
        doc.detach(event, text)?;
        append_fragment(doc, self.audio, "transcript", text)?;
        self.transcript_done = matches!(doc.node(doc.required(event, "final")?)?.value, Value::Bool(true));
        if let Some(timing) = doc.remove(event, "timing")? {
            let target = doc.set(self.audio, "timing", Value::Null)?;
            doc.transplant(target, timing)?;
        }
        Ok(())
    }
    pub fn end(&mut self, doc: &Document, event: usize) -> Result<()> {
        if self.closed
            || !is(doc, event, "status", "completed")?
            || doc.unsigned(doc.required(event, "bytes")?)? != self.bytes
        {
            return Err(Error::Schema);
        }
        self.closed = true;
        Ok(())
    }
}
