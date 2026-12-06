// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/audio/response.rs (client side; the
// upstream side and the grammar both sides share stay in `ck_provider::codec::audio::response`)
use ck_provider::{
    boundary,
    codec::{
        Error, ResponseEgress, Result,
        document::{Document, Value},
        encode,
        event::{Identity, Kind, LocalId},
        internal::Binding,
        media::{self},
    },
};
use ck_stream::{Lease, ScratchLease, Writer};

pub struct Egress {
    binding: Binding,
    /// The `media.start` kind the stream must carry.
    kind: &'static str,
    started: bool,
    media: Option<(LocalId, Document)>,
    index: u64,
    offset: u64,
    ended: bool,
    closed: bool,
    success: bool,
}

impl Egress {
    /// The speech audio's egress.
    pub fn new(owner: &Writer, identity: Option<Identity>) -> Self {
        Self::of(owner, identity, "audio")
    }

    /// The egress of a media object of `kind` (`audio`, `video`).
    pub fn of(owner: &Writer, identity: Option<Identity>, kind: &'static str) -> Self {
        Self {
            binding: Binding::new(owner, identity),
            kind,
            started: false,
            media: None,
            index: 0,
            offset: 0,
            ended: false,
            closed: false,
            success: false,
        }
    }

    /// The mapped JSON string supplied by `media.start`, for the HTTP content-type
    /// header. Available before the first output callback; no MIME is synthesized.
    pub fn content_type(&self) -> Result<Option<(&Document, usize)>> {
        let Some((_, doc)) = &self.media else { return Ok(None) };
        Ok(doc.member(doc.root(), "mime")?.map(|node| (doc, node)))
    }

    fn record(
        &mut self,
        owner: &mut Writer,
        input: Lease,
        mut output: impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let (kind, doc) = self.binding.decode(owner, input)?;
        let root = doc.root();
        let x = doc.required(root, "x_ck")?;
        if matches!(kind, Kind::Error | Kind::Cancelled) {
            return Err(Error::Truncated);
        }
        if !self.started && kind != Kind::ResponseStart {
            return Err(Error::Schema);
        }
        match kind {
            Kind::ResponseStart if !self.started => self.started = true,
            Kind::MediaStart if self.media.is_none() => {
                if !boundary::is(&doc, root, "kind", self.kind)? || !boundary::is(&doc, root, "encoding", "base64")? {
                    return Err(Error::Schema);
                }
                if let Some(mime) = doc.member(root, "mime")? {
                    boundary::string(&doc, mime)?;
                }
                self.media = Some((media::media_id(&doc, x)?, doc));
            }
            Kind::Data | Kind::MediaEnd if !self.ended => {
                let id = self.media.as_ref().ok_or(Error::Schema)?.0;
                if media::media_id(&doc, x)? != id {
                    return Err(Error::Schema);
                }
                if kind == Kind::MediaEnd {
                    if doc.unsigned(doc.required(root, "bytes")?)? != self.offset
                        || !boundary::is(&doc, root, "status", "completed")?
                    {
                        return Err(Error::Truncated);
                    }
                    self.ended = true;
                } else {
                    if doc.unsigned(doc.required(root, "index")?)? != self.index
                        || doc.unsigned(doc.required(root, "offset")?)? != self.offset
                    {
                        return Err(Error::Schema);
                    }
                    let Value::String(text) = doc.node(doc.required(root, "bytes")?)?.value else {
                        return Err(Error::Schema);
                    };
                    let bytes = encode::scratch(owner, |e| media::decode_base64(&doc, text, |bytes| e.bytes(bytes)))?;
                    self.offset = self.offset.checked_add(bytes.len() as u64).ok_or(Error::Limit)?;
                    self.index = self.index.checked_add(1).ok_or(Error::Limit)?;
                    output(bytes)?;
                }
            }
            Kind::Done if self.ended => {
                self.closed = true;
                self.success = true;
            }
            // A job's usage snapshot is accounting's; the file does not carry it.
            Kind::Heartbeat | Kind::Usage => (),
            _ => return Err(Error::Schema),
        }
        Ok(())
    }
}

impl ResponseEgress for Egress {
    fn advance(
        &mut self,
        owner: &mut Writer,
        input: Lease,
        output: impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        if self.closed {
            return Err(Error::Closed);
        }
        let result = self.record(owner, input, output);
        if result.is_err() {
            self.closed = true;
        }
        result
    }

    fn finish(&mut self) -> Result<()> {
        if self.success {
            Ok(())
        } else {
            self.closed = true;
            Err(Error::Truncated)
        }
    }
}
