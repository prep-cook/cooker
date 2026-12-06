// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/codec/multipart.rs
use std::time::Duration;

use ck_provider::codec::{Error, Result, document::Value, internal, source::Span};
use ck_stream::Writer;

use super::State;

const FLUSH_DELAY: Duration = Duration::from_millis(100);

impl State {
    pub(super) fn data(&mut self, owner: &mut Writer, mut span: Span) -> Result<()> {
        let part = self.current.as_mut().ok_or(Error::Schema)?;
        part.bytes = part.bytes.checked_add(span.len()).ok_or(Error::Limit)?;
        if part.bytes > self.limits.part_bytes {
            return Err(Error::Limit);
        }
        while span.start < span.end {
            let held = self.held.get_or_insert(Span {
                start: span.start,
                end: span.start,
            });
            if held.end != span.start {
                return Err(Error::Position);
            }
            self.deadline.get_or_insert(owner.now() + FLUSH_DELAY);
            let take = (ck_provider::codec::DATA_CHUNK_BYTES as u64 - held.len()).min(span.len());
            held.end += take;
            span.start += take;
            if held.len() == ck_provider::codec::DATA_CHUNK_BYTES as u64 {
                self.flush(owner)?;
            }
        }
        Ok(())
    }

    pub(super) fn flush(&mut self, owner: &mut Writer) -> Result<()> {
        let Some(span) = self.held.take() else {
            return Ok(());
        };
        self.deadline = None;
        let mut copied = [0; ck_provider::codec::DATA_CHUNK_BYTES];
        let bytes = match self.input.slice(span)? {
            Some(bytes) => bytes,
            None => {
                let mut len = 0;
                self.input.visit(span, |bytes| {
                    copied[len..len + bytes.len()].copy_from_slice(bytes);
                    len += bytes.len();
                    Ok(())
                })?;
                &copied[..len]
            }
        };
        let part = self.current.as_mut().ok_or(Error::Schema)?;
        part.publisher
            .as_mut()
            .ok_or(Error::Schema)?
            .append(bytes, &mut self.emitter, owner)?;
        let (_, event) = internal::next(owner, &mut self.reader)?;
        let Value::String(text) = event.node(event.required(event.root(), "bytes")?)?.value else {
            return Err(Error::Schema);
        };
        part.chunks.push(self.document.retain_text(event, text)?)?;
        Ok(())
    }
}
