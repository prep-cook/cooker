//! Publication of media lifetimes: a start, data records and an end.

use super::{Base64Fragments, Data, Encoding, Media, bytes};
use crate::codec::{
    Error, Result,
    document::{Document, Text},
    encode::{Encoder, escape},
    event::{Emitter, Kind, Scope},
    source::Span,
};
use ck_stream::{Record, Writer};

pub fn publish(doc: &Document, media: Media, emitter: &mut Emitter, owner: &mut Writer, scope: Scope) -> Result<()> {
    publish_with_attributes(doc, media, emitter, owner, (scope, None), None, None)
}

pub(crate) struct Attributes<'a> {
    pub document: &'a Document,
    pub value: usize,
    pub mime: Option<usize>,
}

pub(crate) fn publish_with_attributes(
    doc: &Document,
    media: Media,
    emitter: &mut Emitter,
    owner: &mut Writer,
    (mut scope, fragment): (Scope, Option<&mut Base64Fragments>),
    attributes: Option<Attributes<'_>>,
    transcript: Option<usize>,
) -> Result<()> {
    scope.media_id = Some(media.id);
    let mut publisher = Publisher::start(emitter, owner, scope, |e| {
        write_format(media, e)?;
        if let Some(attributes) = &attributes {
            if let Some(mime) = attributes.mime {
                e.bytes(b",\"mime\":")?;
                attributes.document.write(mime, e)?;
            }
            e.bytes(b",\"attributes\":")?;
            attributes.document.write(attributes.value, e)?;
        } else if let Some(mime) = media.mime {
            e.bytes(b",\"mime\":")?;
            doc.write(mime, e)?;
        }
        Ok(())
    })?;
    publisher.utf8 = matches!(media.encoding, Encoding::Utf8);
    publisher.collect(emitter, owner, |collect| {
        if let Some(fragment) = fragment {
            fragment.push(doc, media.data.ok_or(Error::Position)?, collect)
        } else {
            bytes(doc, media, collect)
        }
    })?;
    if let Some(transcript) = transcript {
        emitter.emit(
            owner,
            Kind::MediaTranscript,
            scope,
            |e| {
                e.bytes(b",\"text\":")?;
                doc.write(transcript, e)?;
                e.bytes(b",\"final\":true")
            },
            |_| Ok(()),
        )?;
    }
    publisher.end(emitter, owner)
}

/// Writes the kind of a request payload and the form its data records spell it in: text as JSON
/// text, unless a record says otherwise, and any other bytes as base64.
fn write_format(media: Media, e: &mut Encoder<'_, '_>) -> Result<()> {
    e.bytes(b",\"kind\":")?;
    e.string(media.kind)?;
    e.bytes(match media.encoding {
        Encoding::Utf8 => b",\"encoding\":\"utf8\"",
        _ => b",\"encoding\":\"base64\"",
    })
}

pub fn write_reference(media: Media, e: &mut Encoder<'_, '_>) -> Result<()> {
    e.bytes(b"{\"type\":\"x_ck_media\",\"media_id\":")?;
    e.string(media.id.as_str())?;
    e.bytes(match media.encoding {
        Encoding::Utf8 => b",\"value_kind\":\"utf8\"}",
        _ => b",\"value_kind\":\"bytes\"}",
    })
}

/// One media lifetime; payload is committed immediately, never retained on the heap.
pub struct Publisher {
    scope: Scope,
    index: u64,
    offset: u64,
    /// Whether the payload is text; every piece then holds whole characters.
    utf8: bool,
    ended: bool,
}

impl Publisher {
    pub fn begin(doc: &Document, media: Media, emitter: &mut Emitter, owner: &mut Writer) -> Result<Self> {
        let scope = Scope {
            media_id: Some(media.id),
            ..Scope::default()
        };
        let mut publisher = Self::start(emitter, owner, scope, |e| {
            write_format(media, e)?;
            if let Some(mime) = media.mime {
                e.bytes(b",\"mime\":")?;
                doc.write(mime, e)?;
            }
            Ok(())
        })?;
        publisher.utf8 = matches!(media.encoding, Encoding::Utf8);
        Ok(publisher)
    }

    pub fn start(
        emitter: &mut Emitter,
        owner: &mut Writer,
        scope: Scope,
        fields: impl Fn(&mut Encoder<'_, '_>) -> Result<()>,
    ) -> Result<Self> {
        Self::start_with(emitter, owner, scope, fields, |_| Ok(()))
    }

    /// [`Self::start`] with `provenance` members on the `media.start` record's `x_ck`.
    pub(crate) fn start_with(
        emitter: &mut Emitter,
        owner: &mut Writer,
        scope: Scope,
        fields: impl Fn(&mut Encoder<'_, '_>) -> Result<()>,
        provenance: impl Fn(&mut Encoder<'_, '_>) -> Result<()>,
    ) -> Result<Self> {
        emitter.emit(owner, Kind::MediaStart, scope, fields, provenance)?;
        Ok(Self {
            scope,
            index: 0,
            offset: 0,
            utf8: false,
            ended: false,
        })
    }

    /// The most payload bytes the next data record can hold.
    pub fn capacity(&self, emitter: &Emitter) -> Result<usize> {
        emitter.data_capacity(self.scope, self.index, self.offset)
    }

    pub fn append(&mut self, bytes: &[u8], emitter: &mut Emitter, owner: &mut Writer) -> Result<()> {
        self.record(bytes, emitter, owner).map(drop)
    }

    /// Publishes `bytes` as one data record and returns it with its string, whose span counts
    /// from the record's start. Text is escaped once, as [`Encoder::escaped`] spells it, so
    /// egress can copy it. When the escapes take more room than base64, the record is base64.
    pub(super) fn record(&mut self, bytes: &[u8], emitter: &mut Emitter, owner: &mut Writer) -> Result<(Record, Data)> {
        use base64::Engine;
        if self.ended {
            return Err(Error::Closed);
        }
        if bytes.len() > self.capacity(emitter)? {
            return Err(Error::EventTooLarge);
        }
        let mut encoded = [0; 49_152];
        let mut count = 0;
        let mut utf8 = self.utf8;
        if utf8 {
            let text = std::str::from_utf8(bytes).map_err(|_| Error::Utf8)?;
            let room = &mut encoded[..bytes.len().div_ceil(3) * 4];
            utf8 = escape(text.as_bytes(), |run| {
                let end = count + run.len();
                room.get_mut(count..end).ok_or(Error::Limit)?.copy_from_slice(run);
                count = end;
                Ok(())
            })
            .is_ok();
        }
        if !utf8 {
            count = base64::engine::general_purpose::STANDARD
                .encode_slice(bytes, &mut encoded)
                .map_err(|_| Error::Schema)?;
        }
        let encoded = &encoded[..count];
        let span = std::cell::Cell::new(Span::default());
        let record = emitter.emit(
            owner,
            Kind::Data,
            self.scope,
            |e| {
                e.bytes(b",\"index\":")?;
                e.unsigned(self.index)?;
                e.bytes(b",\"offset\":")?;
                e.unsigned(self.offset)?;
                if self.utf8 && !utf8 {
                    e.bytes(b",\"encoding\":\"base64\"")?;
                }
                e.bytes(b",\"bytes\":")?;
                let start = e.mark();
                e.bytes(b"\"")?;
                e.bytes(encoded)?;
                e.bytes(b"\"")?;
                span.set(Span { start, end: e.mark() });
                Ok(())
            },
            |_| Ok(()),
        )?;
        self.index = self.index.checked_add(1).ok_or(Error::Limit)?;
        self.offset = self.offset.checked_add(bytes.len() as u64).ok_or(Error::Limit)?;
        let text = Text {
            source: 0,
            span: span.get(),
        };
        Ok((record, Data { text, utf8 }))
    }

    /// How many of `bytes` fit in `room` without splitting a character of text.
    pub fn split(&self, bytes: &[u8], room: usize) -> usize {
        let mut end = bytes.len().min(room);
        while self.utf8 && end < bytes.len() && bytes[end] & 0xc0 == 0x80 {
            end -= 1;
        }
        end
    }

    pub fn collect(
        &mut self,
        emitter: &mut Emitter,
        owner: &mut Writer,
        decode: impl FnOnce(&mut dyn FnMut(&[u8]) -> Result<()>) -> Result<()>,
    ) -> Result<()> {
        let mut chunk = [0; crate::codec::DATA_CHUNK_BYTES];
        let mut len = 0;
        let mut ceiling = self.capacity(emitter)?;
        decode(&mut |mut bytes| {
            while !bytes.is_empty() {
                let taken = self.split(bytes, ceiling - len);
                chunk[len..len + taken].copy_from_slice(&bytes[..taken]);
                len += taken;
                bytes = &bytes[taken..];
                if len == ceiling || !bytes.is_empty() {
                    self.append(&chunk[..len], emitter, owner)?;
                    len = 0;
                    ceiling = self.capacity(emitter)?;
                }
            }
            Ok(())
        })?;
        if len != 0 {
            self.append(&chunk[..len], emitter, owner)?;
        }
        Ok(())
    }

    pub fn end(&mut self, emitter: &mut Emitter, owner: &mut Writer) -> Result<()> {
        if self.ended {
            return Err(Error::Closed);
        }
        emitter.emit(
            owner,
            Kind::MediaEnd,
            self.scope,
            |e| {
                e.bytes(b",\"bytes\":")?;
                e.unsigned(self.offset)?;
                e.bytes(b",\"status\":\"completed\"")
            },
            |_| Ok(()),
        )?;
        self.ended = true;
        Ok(())
    }
}
