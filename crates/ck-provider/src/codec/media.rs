mod data_uri;
mod decode;
mod publisher;
mod retained;

pub use data_uri::{DataUriPrefix, data_uri_metadata, data_uri_prefix};
pub use decode::bytes;
pub use decode::{Base64Fragments, Data, InputDecoder, decode_base64, write_base64_fragments, write_encoded_chunks};
pub(crate) use publisher::{Attributes, publish_with_attributes};
pub use publisher::{Publisher, publish, write_reference};

use super::{
    Error, Result,
    document::{Document, Text, Value},
    encode::Encoder,
    event::{Emitter, Kind, LocalId},
};
use ck_stream::{MetadataPermit, Writer};
use decode::{Reencoder, text_bytes};

#[derive(Clone, Copy)]
pub enum Encoding {
    Base64,
    Base64AnyAlphabet,
    DataUri { skip: u64 },
    Utf8,
}

#[derive(Clone, Copy)]
pub struct Media {
    pub node: usize,
    pub id: LocalId,
    pub data: Option<Text>,
    pub encoding: Encoding,
    pub kind: &'static str,
    pub mime: Option<usize>,
}

struct Entry {
    media: Media,
    lineage: [Option<(usize, u64)>; 128],
    /// The base64 strings of the data records, once the payload has records; those of text are
    /// children of its node instead.
    chunks: Option<super::table::Table<Text>>,
    active: bool,
}

pub struct Registry {
    entries: Vec<Entry>,
    /// The active entry registered at each node.
    active: std::collections::HashMap<usize, usize>,
    metadata: MetadataPermit,
    document: Option<u64>,
}

impl Registry {
    pub fn new(owner: &mut Writer) -> Result<Self> {
        Ok(Self {
            entries: Vec::new(),
            active: std::collections::HashMap::new(),
            metadata: owner.reserve_metadata(0)?,
            document: None,
        })
    }

    pub fn validate_document(&self, doc: &Document) -> Result<()> {
        self.metadata.check_live()?;
        if doc.stream_id() != self.metadata.stream_id() || self.document.is_some_and(|id| id != doc.id()) {
            return Err(Error::Position);
        }
        Ok(())
    }
    pub fn get(&self, doc: &Document, node: usize) -> Result<Option<Media>> {
        self.validate_document(doc)?;
        let Some(entry) = self.active.get(&node).map(|&index| &self.entries[index]) else {
            return Ok(None);
        };
        if lineage(doc, node)? != entry.lineage {
            return Err(Error::Position);
        }
        if matches!(entry.media.encoding, Encoding::Utf8) && matches!(doc.node(node)?.value, Value::Utf8Media) {
            return Ok(Some(entry.media));
        }
        let kind = doc.required(node, "type")?;
        let id = doc.required(node, "media_id")?;
        if !doc.string_is(kind, "x_ck_media")? || !doc.string_is(id, entry.media.id.as_str())? {
            return Err(Error::Position);
        }
        Ok(Some(entry.media))
    }
    pub fn register(
        &mut self,
        doc: &mut Document,
        node: usize,
        data: Text,
        encoding: Encoding,
        kind: &'static str,
        mime: Option<usize>,
    ) -> Result<Media> {
        self.register_payload(doc, node, Some(data), encoding, kind, mime)
    }

    /// Register binary input that will be supplied by media records, not a JSON string.
    pub fn register_binary(
        &mut self,
        doc: &mut Document,
        node: usize,
        kind: &'static str,
        mime: Option<usize>,
    ) -> Result<Media> {
        self.register_payload(doc, node, None, Encoding::Base64, kind, mime)
    }

    fn register_payload(
        &mut self,
        doc: &mut Document,
        node: usize,
        data: Option<Text>,
        encoding: Encoding,
        kind: &'static str,
        mime: Option<usize>,
    ) -> Result<Media> {
        self.validate_document(doc)?;
        self.document = Some(doc.id());
        self.reserve()?;
        let id = local_id(b'm', self.entries.len() as u64)?;
        let media = Media {
            node,
            id,
            data,
            encoding,
            kind,
            mime,
        };
        if matches!(encoding, Encoding::Utf8) {
            doc.replace(node, Value::Utf8Media)?;
        } else {
            doc.replace(node, Value::Object)?;
            doc.set(node, "type", Value::Text("x_ck_media"))?;
            doc.set_id(node, "media_id", id)?;
            doc.set(node, "value_kind", Value::Text("bytes"))?;
        }
        self.entries.push(Entry {
            media,
            lineage: lineage(doc, node)?,
            chunks: None,
            active: true,
        });
        self.active.insert(node, self.entries.len() - 1);
        Ok(media)
    }
    /// Grows the entry table and node index, charging their metadata quota, before one more
    /// entry is pushed.
    fn reserve(&mut self) -> Result<()> {
        // A hash table slot holds the pair and one control byte.
        let slot = std::mem::size_of::<(usize, usize)>() + 1;
        if self.entries.len() == self.entries.capacity() {
            let capacity = self.entries.capacity().max(4).checked_mul(2).ok_or(Error::Limit)?;
            let charge = |entries: usize| {
                entries
                    .checked_mul(std::mem::size_of::<Entry>())
                    .and_then(|bytes| bytes.checked_add(entries.checked_mul(2)?.checked_mul(slot)?))
                    .ok_or(Error::Limit)
            };
            self.metadata.resize(charge(capacity)?)?;
            self.entries
                .try_reserve_exact(capacity - self.entries.len())
                .map_err(|_| Error::Limit)?;
            self.active
                .try_reserve(capacity.saturating_sub(self.active.len()))
                .map_err(|_| Error::Limit)?;
            self.metadata
                .resize(charge(self.entries.capacity().max(self.active.capacity() / 2))?)?;
        }
        Ok(())
    }
    pub fn entries(&self) -> impl Iterator<Item = Media> + '_ {
        self.entries
            .iter()
            .filter(|entry| entry.active)
            .map(|entry| entry.media)
    }
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    /// Beside the now-public [`Registry::len`] (ck-translate reads it); clippy
    /// `len_without_is_empty`.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub fn at(&self, index: usize) -> Media {
        self.entries[index].media
    }

    pub fn validate_registrations(&self, doc: &Document, from: usize) -> Result<()> {
        for media in self.entries[from.min(self.entries.len())..]
            .iter()
            .filter(|entry| entry.active)
            .map(|entry| entry.media)
        {
            if lineage(doc, media.node)?
                .iter()
                .flatten()
                .any(|(node, _)| *node == doc.root())
            {
                self.get(doc, media.node)?.ok_or(Error::Position)?;
            }
        }
        Ok(())
    }

    /// Only ingress normalization may relocate bindings; ordinary get never refreshes lineage.
    /// Entries before `from` belong to earlier messages, which normalization leaves untouched.
    pub fn relocate_ingress(&mut self, doc: &Document, from: usize) -> Result<()> {
        self.validate_document(doc)?;
        for (index, entry) in self.entries.iter_mut().enumerate().skip(from) {
            if !entry.active {
                continue;
            }
            if matches!(entry.media.encoding, Encoding::Utf8)
                && !matches!(doc.node(entry.media.node)?.value, Value::Utf8Media)
            {
                entry.active = false;
                if self.active.get(&entry.media.node) == Some(&index) {
                    self.active.remove(&entry.media.node);
                }
            } else {
                entry.lineage = lineage(doc, entry.media.node)?;
            }
        }
        Ok(())
    }

    pub fn update_mime(&mut self, node: usize, mime: Option<usize>) {
        if let Some(&index) = self.active.get(&node) {
            self.entries[index].media.mime = mime;
        }
    }

    pub fn retain(
        &mut self,
        doc: &mut Document,
        index: usize,
        owner: &mut Writer,
        reader: &mut ck_stream::Reader,
    ) -> Result<()> {
        if self.retain_record(doc, index, owner, reader)? != Kind::MediaStart {
            return Err(Error::Schema);
        }
        while self.retain_record(doc, index, owner, reader)? != Kind::MediaEnd {}
        Ok(())
    }

    pub fn retain_record(
        &mut self,
        doc: &mut Document,
        index: usize,
        owner: &mut Writer,
        reader: &mut ck_stream::Reader,
    ) -> Result<Kind> {
        let (kind, event) = super::internal::next(owner, reader)?;
        match kind {
            Kind::MediaStart => {
                let entry = &mut self.entries[index];
                entry.chunks = Some(super::table::Table::new(owner)?);
                entry.media.data = None;
            }
            Kind::Data => {
                let data = Data::read(&event, matches!(self.entries[index].media.encoding, Encoding::Utf8))?;
                let text = doc.retain_text(event, data.text)?;
                self.push(doc, index, Data { text, ..data })?;
            }
            Kind::MediaEnd => (),
            _ => return Err(Error::Schema),
        }
        Ok(kind)
    }

    /// Publishes `bytes` as one data record of the open payload `index` and binds it from the
    /// coordinates it was written at, so it is not read back.
    pub fn append(
        &mut self,
        doc: &mut Document,
        (index, publisher): (usize, &mut Publisher),
        bytes: &[u8],
        emitter: &mut Emitter,
        owner: &mut Writer,
        reader: &mut ck_stream::Reader,
    ) -> Result<()> {
        let (record, data) = publisher.record(bytes, emitter, owner)?;
        let lease = super::internal::committed(reader, record)?;
        let text = doc.bind_text(owner, lease, data.text.span)?;
        self.push(doc, index, Data { text, ..data })
    }

    /// Adds one data record's string to payload `index`.
    fn push(&mut self, doc: &mut Document, index: usize, data: Data) -> Result<()> {
        let entry = &mut self.entries[index];
        if matches!(entry.media.encoding, Encoding::Utf8) {
            return data.append_to(doc, entry.media.node);
        }
        entry.chunks.as_mut().ok_or(Error::Schema)?.push(data.text)?;
        Ok(())
    }

    /// Writes a registered payload in the form its current semantics select. A data URI payload
    /// takes its media type from `mime`, the part's current MIME member; without one the media
    /// type is empty. A plain base64 payload becomes a data URI when `uri_carrier` allows one and
    /// the part has a MIME, so a supplied media type is never dropped.
    pub fn write_value(
        &self,
        doc: &Document,
        node: usize,
        (mime, uri_carrier): (Option<usize>, bool),
        e: &mut Encoder<'_, '_>,
    ) -> Result<()> {
        let media = self.get(doc, node)?.ok_or(Error::Position)?;
        let entry = &self.entries[*self.active.get(&node).ok_or(Error::Position)?];
        if matches!(media.encoding, Encoding::Utf8) {
            if entry.chunks.is_none() {
                let text = media.data.ok_or(Error::Position)?;
                return e.span(doc.source(text)?, text.span);
            }
            // Every control character of this carrier is spelled `\u00xx`, unlike in the records.
            return e.quoted_json(|e| text_bytes(doc, node, |bytes| e.bytes(bytes)));
        }
        e.bytes(b"\"")?;
        if matches!(media.encoding, Encoding::DataUri { .. }) || (uri_carrier && mime.is_some()) {
            e.bytes(b"data:")?;
            if let Some(mime) = mime {
                doc.write_contents(mime, e)?;
            }
            e.bytes(b";base64,")?;
        }
        Self::write_bytes(entry, doc, media, e)?;
        e.bytes(b"\"")
    }

    /// Writes a registered payload as one plain base64 JSON string, whatever its original form:
    /// a data URI loses its prefix and text is encoded from its UTF-8 bytes. Protocol encoders
    /// whose carrier names the media type in a separate field call this.
    pub fn write_base64(&self, doc: &Document, node: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
        let media = self.get(doc, node)?.ok_or(Error::Position)?;
        let entry = &self.entries[*self.active.get(&node).ok_or(Error::Position)?];
        e.bytes(b"\"")?;
        Self::write_bytes(entry, doc, media, e)?;
        e.bytes(b"\"")
    }

    /// Streams a registered payload's decoded bytes, from retained records when the payload has
    /// them and from its string otherwise.
    pub fn raw_bytes(&self, doc: &Document, node: usize, emit: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        let media = self.get(doc, node)?.ok_or(Error::Position)?;
        let entry = &self.entries[*self.active.get(&node).ok_or(Error::Position)?];
        Self::payload(entry, doc, media, emit)
    }

    /// The payload's decoded bytes, from retained records when the payload has them and from its
    /// string otherwise.
    fn payload(entry: &Entry, doc: &Document, media: Media, mut emit: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        let Some(chunks) = &entry.chunks else {
            return bytes(doc, media, emit);
        };
        if matches!(media.encoding, Encoding::Utf8) {
            return text_bytes(doc, media.node, emit);
        }
        for text in chunks.iter() {
            decode_base64(doc, *text, &mut emit)?;
        }
        Ok(())
    }

    /// Writes the payload's bytes as base64 without quotes and without any data URI prefix, so
    /// the caller can write the current media type.
    fn write_bytes(entry: &Entry, doc: &Document, media: Media, e: &mut Encoder<'_, '_>) -> Result<()> {
        let mut encoder = Reencoder::default();
        Self::payload(entry, doc, media, |bytes| encoder.push(bytes, e))?;
        encoder.finish(e)
    }
}

fn lineage(doc: &Document, node: usize) -> Result<[Option<(usize, u64)>; 128]> {
    let mut result = [None; 128];
    let mut at = Some(node);
    for slot in &mut result {
        let Some(index) = at else {
            return Ok(result);
        };
        let node = doc.node(index)?;
        *slot = Some((index, node.revision));
        at = node.parent;
    }
    if at.is_some() {
        return Err(Error::Limit);
    }
    Ok(result)
}

/// Reads the media ID of a canonical record's `x_ck` correlation.
pub fn media_id(doc: &Document, x: usize) -> Result<LocalId> {
    super::identity::local(doc, doc.required(x, "media_id")?)
}

pub fn local_id(prefix: u8, mut index: u64) -> Result<LocalId> {
    let mut bytes = [0u8; 21];
    let mut start = bytes.len();
    loop {
        start -= 1;
        bytes[start] = b'0' + (index % 10) as u8;
        index /= 10;
        if index == 0 {
            break;
        }
    }
    start -= 1;
    bytes[start] = prefix;
    LocalId::new(std::str::from_utf8(&bytes[start..]).map_err(|_| Error::Schema)?)
}
