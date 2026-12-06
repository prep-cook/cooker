// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/responses/audio.rs
use super::response::append_fragment;
use crate::codec::{
    Error, Result,
    document::{Document, Value},
    event::{Emitter, Kind, LocalId, Scope},
    media::{Base64Fragments, Publisher},
};
use ck_stream::Writer;
use sha2::{Digest, Sha256};

pub(super) struct Ingress {
    scope: Scope,
    publisher: Publisher,
    decoder: Base64Fragments,
    hash: Sha256,
    transcript: Document,
    audio_seen: bool,
    audio_done: bool,
    transcript_seen: bool,
    transcript_done: bool,
    closed: bool,
    /// Started from the snapshot's `audio` object, whose metadata `media.start` already carries.
    native: bool,
    /// Fed by the buffered body parser, which replaced the payload string with null.
    buffered: bool,
}

impl Ingress {
    pub fn start(
        owner: &mut Writer,
        emitter: &mut Emitter,
        id: LocalId,
        native: Option<(&Document, usize)>,
    ) -> Result<Self> {
        let scope = Scope {
            choice_index: Some(0),
            media_id: Some(id),
            ..Scope::default()
        };
        let publisher = Publisher::start(emitter, owner, scope, |e| {
            e.bytes(b",\"kind\":\"audio\",\"encoding\":\"base64\"")?;
            if let Some((doc, node)) = native {
                if let Some(mime) = doc.member(node, "mime_type")? {
                    e.bytes(b",\"mime\":")?;
                    doc.write(mime, e)?;
                }
                e.bytes(b",\"attributes\":{\"protocol\":\"responses\",\"field\":\"audio\",\"native\":")?;
                super::object(doc, node, &["data", "transcript"], e)?;
                e.bytes(b",\"data_present\":")?;
                e.bytes(if doc.member(node, "data")?.is_some() {
                    b"true"
                } else {
                    b"false"
                })?;
                e.bytes(b"}")
            } else {
                e.bytes(b",\"attributes\":{\"protocol\":\"responses\",\"field\":\"stream\"}")
            }
        })?;
        Ok(Self {
            scope,
            publisher,
            decoder: Base64Fragments::default(),
            hash: Sha256::new(),
            transcript: super::mapped(owner, |e| e.bytes(b"{}"))?,
            audio_seen: false,
            audio_done: false,
            transcript_seen: false,
            transcript_done: false,
            closed: false,
            native: native.is_some(),
            buffered: false,
        })
    }

    pub fn data(&mut self, owner: &mut Writer, emitter: &mut Emitter, doc: &Document, node: usize) -> Result<()> {
        if self.closed || self.audio_done {
            return Err(Error::Schema);
        }
        let Value::String(text) = doc.node(node)?.value else {
            return Err(Error::Schema);
        };
        self.audio_seen = true;
        self.publisher.collect(emitter, owner, |emit| {
            self.decoder.push(doc, text, |bytes| {
                self.hash.update(bytes);
                emit(bytes)
            })
        })
    }

    /// Publishes the bytes that `decode` yields from one validated span of a buffered body's
    /// `audio.data` string.
    pub fn buffered(
        &mut self,
        owner: &mut Writer,
        emitter: &mut Emitter,
        decode: impl FnOnce(&mut dyn FnMut(&[u8]) -> Result<()>) -> Result<()>,
    ) -> Result<()> {
        if self.closed || self.audio_done {
            return Err(Error::Schema);
        }
        self.audio_seen = true;
        self.buffered = true;
        self.publisher.collect(emitter, owner, decode)
    }

    pub fn audio_done(&mut self) -> Result<()> {
        if self.closed || self.audio_done || !self.decoder.complete() {
            return Err(Error::Schema);
        }
        self.audio_seen = true;
        self.audio_done = true;
        Ok(())
    }

    pub fn transcript(
        &mut self,
        owner: &mut Writer,
        emitter: &mut Emitter,
        doc: &Document,
        node: usize,
        snapshot: bool,
    ) -> Result<()> {
        if self.closed {
            return Err(Error::Schema);
        }
        let old = self.transcript.member(self.transcript.root(), "text")?;
        let fragment = if snapshot {
            super::response::suffix(owner, &self.transcript, old, doc, node)?
        } else {
            super::mapped(owner, |e| doc.write(node, e))?
        };
        let empty = fragment.chars(fragment.root())?.next_scalar()?.is_none();
        if self.transcript_done && !empty {
            return Err(Error::Schema);
        }
        if !self.transcript_seen || !empty {
            emitter.emit(
                owner,
                Kind::MediaTranscript,
                self.scope,
                |e| {
                    e.bytes(b",\"text\":")?;
                    fragment.write(fragment.root(), e)?;
                    e.bytes(b",\"final\":false")?;
                    let parent = doc.node(node)?.parent.ok_or(Error::Schema)?;
                    super::member(doc, parent, "timing", e)
                },
                |_| Ok(()),
            )?;
            let imported = self.transcript.absorb(fragment)?;
            let root = self.transcript.root();
            append_fragment(&mut self.transcript, root, "text", imported)?;
        }
        self.transcript_seen = true;
        Ok(())
    }

    pub fn transcript_done(&mut self, owner: &mut Writer, emitter: &mut Emitter) -> Result<()> {
        if self.closed || self.transcript_done {
            return Err(Error::Schema);
        }
        emitter.emit(
            owner,
            Kind::MediaTranscript,
            self.scope,
            |e| e.bytes(b",\"text\":\"\",\"final\":true"),
            |_| Ok(()),
        )?;
        self.transcript_seen = true;
        self.transcript_done = true;
        Ok(())
    }

    pub fn snapshot(&mut self, owner: &mut Writer, emitter: &mut Emitter, doc: &Document, node: usize) -> Result<()> {
        // Buffered audio was published as it arrived; its snapshot holds null in place of data.
        if let Some(data) = doc.member(node, "data")?
            && !self.buffered
        {
            if self.audio_seen {
                if !self.decoder.complete()
                    || super::image::digest(doc, data)? != <[u8; 32]>::from(self.hash.clone().finalize())
                {
                    return Err(Error::Schema);
                }
            } else {
                self.data(owner, emitter, doc, data)?;
                self.audio_done()?;
            }
        }
        if let Some(text) = doc.member(node, "transcript")? {
            self.transcript(owner, emitter, doc, text, true)?;
            if !self.transcript_done {
                self.transcript_done(owner, emitter)?;
            }
        }
        self.late_metadata(owner, emitter, doc, node)
    }

    /// Publishes the metadata of a snapshot `audio` object that arrives after streamed audio
    /// started the media, as a `responses.audio` record egress merges into the audio. Buffered
    /// audio starts before the members that follow `data`, so it sends the record too.
    fn late_metadata(&mut self, owner: &mut Writer, emitter: &mut Emitter, doc: &Document, node: usize) -> Result<()> {
        let mut late = false;
        for field in doc.children(node)? {
            let name = doc.node(field)?.name.ok_or(Error::Schema)?;
            late |= !doc.name_is(name, "data")? && !doc.name_is(name, "transcript")?;
        }
        if (self.native && !self.buffered) || !late {
            return Ok(());
        }
        emitter.emit(
            owner,
            Kind::Opaque,
            self.scope,
            |e| {
                e.bytes(b",\"name\":\"responses.audio\",\"format\":\"json\",\"value\":")?;
                super::object(doc, node, &["data", "transcript"], e)
            },
            |_| Ok(()),
        )?;
        Ok(())
    }

    pub fn finish(&mut self, owner: &mut Writer, emitter: &mut Emitter) -> Result<()> {
        if self.closed || (self.audio_seen && !self.audio_done) || (self.transcript_seen && !self.transcript_done) {
            return Err(Error::Truncated);
        }
        self.publisher.end(emitter, owner)?;
        self.closed = true;
        Ok(())
    }
}
