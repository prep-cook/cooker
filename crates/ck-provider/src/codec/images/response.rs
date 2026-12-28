use ck_stream::{ScratchLease, Writer};

mod events;
pub(in crate::codec) mod usage;
pub(crate) use usage::sent_tool;

use super::request::present;

use crate::{
    boundary,
    codec::video::Ledger,
    codec::{
        self, BodyMode, Error, ResponseIngress, Result,
        chat::response::sse_provenance,
        document::{Document, Value},
        encode::Encoder,
        event::{Direction, Emitter, Identity, Kind, Scope},
        json,
        media::{self, Publisher},
        source::Source,
        sse,
        table::Table,
    },
};

/// Which upstream dialect a response body speaks. `OpenAi` and `Xai` share the Images JSON
/// (buffered) and `image_generation.*` / `image_edit.*` events (OpenAI SSE only); `Codex` is the
/// Responses event stream of the forced `image_generation` tool.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Wire {
    OpenAi,
    Xai,
    Codex,
}

impl Wire {
    fn protocol(self) -> &'static str {
        match self {
            Self::OpenAi => "openai-images",
            Self::Xai => "xai-images",
            Self::Codex => "codex",
        }
    }
}

/// What a deferred xAI image answer is to its job (X16): the create's acknowledgement naming the
/// job, a poll the upstream answered 202 while the job runs, or a poll's 200, which holds the
/// images or the job's `error`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Deferred {
    Accepted,
    Pending,
    Polled,
}

/// A deferred answer's job: the job a poll asked for, and the table its usage is charged against
/// once.
struct Job {
    phase: Deferred,
    id: Option<String>,
    ledger: Box<dyn Ledger>,
}

/// Members of an Images response that map to canonical records.
const TOP: &[&str] = &[
    "created",
    "data",
    "usage",
    "background",
    "output_format",
    "quality",
    "size",
];
const ITEM: &[&str] = &[
    "b64_json",
    "url",
    "revised_prompt",
    "type",
    "partial_image_index",
    "created_at",
    "usage",
    "size",
    "quality",
    "background",
    "output_format",
];
const CODEX_ITEM: &[&str] = &[
    "id",
    "type",
    "status",
    "action",
    "result",
    "revised_prompt",
    "output_format",
    "size",
    "background",
    "quality",
    "partial_image_b64",
    "partial_image_index",
];

const IMAGE_CALL: &str = "image_generation_call";

/// One SSE record the canonical records of an image keep in `X.source.sse`.
type Sse<'a> = (&'a Source, &'a sse::Event);

/// One image occurrence read from a document: where its fields are and how it is published.
struct Image<'a> {
    doc: &'a Document,
    /// The object holding `b64_json`/`url`/`revised_prompt`.
    item: usize,
    /// The object holding values shared by every image of the response.
    top: usize,
    b64: Option<usize>,
    url: Option<usize>,
    partial: bool,
    /// The creation time this image's source reports, when it reports one per image.
    created: Option<(&'a Document, usize)>,
    /// The record the image came from.
    sse: Option<Sse<'a>>,
    /// Encoded SSE fields retained with a delayed Codex result.
    provenance: Option<&'a ScratchLease>,
    /// Native objects whose unknown members are encoded only when the image is published.
    original: Option<&'a [(usize, &'a str, &'a [&'a str])]>,
    /// Known names of `item`; its other members are kept in `X.original`.
    known: &'a [&'a str],
}

impl Image<'_> {
    fn pick(&self, name: &str) -> Result<Option<usize>> {
        match present(self.doc, self.item, name)? {
            Some(node) => Ok(Some(node)),
            None if self.top != self.item => present(self.doc, self.top, name),
            None => Ok(None),
        }
    }

    /// Writes `,"name":value` of the settings the response reports for this image.
    fn settings(&self, e: &mut Encoder<'_, '_>) -> Result<()> {
        for name in SETTINGS {
            if let Some(node) = self.pick(name)? {
                e.bytes(b",")?;
                e.string(name)?;
                e.bytes(b":")?;
                self.doc.write(node, e)?;
            }
        }
        Ok(())
    }
}

/// Settings of an image the response reports, kept with its media or, for a URL result, on its
/// `image.result`.
const SETTINGS: [&str; 4] = ["output_format", "size", "quality", "background"];

/// A non-empty string member: an empty `b64_json` or `url` is no image.
fn nonempty(doc: &Document, node: usize) -> Result<usize> {
    boundary::string(doc, node)?;
    if doc.chars(node)?.next_scalar()?.is_none() {
        return Err(Error::Schema);
    }
    Ok(node)
}

/// A member that is present and, when a string, not empty.
fn filled(doc: &Document, parent: usize, name: &str) -> Result<Option<usize>> {
    Ok(match present(doc, parent, name)? {
        Some(node)
            if matches!(doc.node(node)?.value, Value::String(_)) && doc.chars(node)?.next_scalar()?.is_none() =>
        {
            None
        }
        member => member,
    })
}

struct State {
    wire: Wire,
    tool_model: Option<String>,
    emitter: Emitter,
    started: bool,
    images: u64,
    partials: u64,
    /// The tokens of the largest usage report so far; `None` before the first one.
    usage: Option<u64>,
    completed: bool,
    terminal: bool,
    /// Codex `output_item.done` documents and provenance, held until `response.completed`
    /// brings the usage that precedes their media.
    calls: Table<(Document, ScratchLease)>,
    /// Set for a deferred xAI answer.
    job: Option<Job>,
}

/// One image response: buffered JSON, or SSE events. `finish` means complete framing.
pub struct Ingress {
    owner: u64,
    input: Option<Source>,
    sse: Option<sse::Scanner>,
    json: Option<json::Scanner>,
    state: State,
    limit: u64,
    closed: bool,
}

impl Ingress {
    /// `limit` bounds one buffered body or one SSE event, which hold the image as base64 in mapped
    /// storage until their media is published. `Xai` has no event stream.
    pub fn new(owner: &mut Writer, identity: Identity, wire: Wire, mode: BodyMode, limit: u64) -> Result<Self> {
        if identity.direction != Direction::Response || (wire == Wire::Xai && mode == BodyMode::Streaming) {
            return Err(Error::Schema);
        }
        if wire == Wire::Codex && mode == BodyMode::Buffered {
            return Err(Error::Unsupported);
        }
        Ok(Self {
            owner: owner.id(),
            input: Some(Source::new(owner)?),
            sse: if mode == BodyMode::Streaming {
                Some(sse::Scanner::new(owner, limit)?)
            } else {
                None
            },
            json: if mode == BodyMode::Buffered {
                Some(json::Scanner::new(owner, limit)?)
            } else {
                None
            },
            state: State {
                wire,
                tool_model: None,
                emitter: Emitter::new(identity),
                started: false,
                images: 0,
                partials: 0,
                usage: None,
                completed: false,
                terminal: false,
                calls: Table::new(owner)?,
                job: None,
            },
            limit,
            closed: false,
        })
    }

    /// The forced tool's model need not be echoed in the response.
    pub(crate) fn set_tool_model(&mut self, model: Option<String>) {
        self.state.tool_model = model;
    }

    /// A deferred xAI answer (buffered JSON): `job` is the job a poll asked for, and none for the
    /// create, whose answer names it. The answer becomes one `image.job` operation, or for a
    /// finished poll the images with the job's usage, which `ledger` charges once.
    pub fn deferred(
        owner: &mut Writer,
        identity: Identity,
        phase: Deferred,
        job: Option<&str>,
        limit: u64,
        ledger: Box<dyn Ledger>,
    ) -> Result<Self> {
        match (phase, job) {
            (Deferred::Accepted, None) => {}
            (Deferred::Pending | Deferred::Polled, Some(id)) if !id.is_empty() => {}
            _ => return Err(Error::Schema),
        }
        let mut ingress = Self::new(owner, identity, Wire::Xai, BodyMode::Buffered, limit)?;
        ingress.state.job = Some(Job {
            phase,
            id: job.map(str::to_owned),
            ledger,
        });
        Ok(ingress)
    }

    fn report(&mut self, owner: &mut Writer, result: Result<()>) -> Result<()> {
        if let Err(error) = &result {
            self.closed = true;
            if !matches!(error, Error::Storage(_)) && !self.state.terminal {
                self.state.terminal = true;
                codec::upstream_failure(&mut self.state.emitter, owner, 502, "upstream")?;
            }
        }
        result
    }
}

impl ResponseIngress for Ingress {
    fn advance(&mut self, owner: &mut Writer, bytes: &[u8]) -> Result<()> {
        boundary::enter(self.owner, owner, self.closed)?;
        let result = (|| {
            let source = self.input.as_mut().ok_or(Error::Closed)?;
            if bytes.len() as u64 > self.limit.saturating_sub(source.len()) && self.json.is_some() {
                return Err(Error::EventTooLarge);
            }
            source.push_bytes(owner, bytes)?;
            if let Some(scanner) = &mut self.json {
                return scanner.advance(source);
            }
            let scanner = self.sse.as_mut().ok_or(Error::Closed)?;
            let state = &mut self.state;
            scanner.advance(source, |event| state.event(owner, source, event))?;
            source.release_before(scanner.consumed())
        })();
        self.report(owner, result)
    }

    fn finish(&mut self, owner: &mut Writer) -> Result<()> {
        boundary::enter(self.owner, owner, self.closed)?;
        let result = (|| {
            if let Some(mut scanner) = self.json.take() {
                let source = self.input.take().ok_or(Error::Closed)?;
                let pending = self
                    .state
                    .job
                    .as_ref()
                    .is_some_and(|job| job.phase == Deferred::Pending);
                // xAI may answer a running job's poll with 202 and no body; the polled job is known.
                let doc = if pending && source.is_empty() {
                    boundary::mapped(owner, |e| e.bytes(b"{}"))?
                } else {
                    scanner.finish(&source)?;
                    Document::from_scanned(owner, source, scanner)?
                };
                self.state.buffered(owner, &doc)?;
            } else {
                let scanner = self.sse.as_mut().ok_or(Error::Closed)?;
                let source = self.input.as_ref().ok_or(Error::Closed)?;
                let state = &mut self.state;
                scanner.finish(source, |event| state.event(owner, source, event))?;
                let ended = match state.wire {
                    Wire::Codex => state.completed,
                    _ => state.images != 0,
                };
                if !ended {
                    return Err(Error::Truncated);
                }
            }
            self.state.terminal = true;
            self.state
                .emitter
                .emit(owner, Kind::Done, Scope::default(), |_| Ok(()), |_| Ok(()))?;
            Ok(())
        })();
        let result = self.report(owner, result);
        self.closed = true;
        result
    }

    fn fail(&mut self, owner: &mut Writer, status: u16, scope: &'static str) -> Result<()> {
        boundary::enter(self.owner, owner, self.closed)?;
        self.closed = true;
        self.state.terminal = true;
        codec::upstream_failure(&mut self.state.emitter, owner, status, scope)
    }
}

impl State {
    /// Publishes one image: its media lifetime when it carries base64, and for a finished image
    /// the `image.result` operation naming the media or the upstream URL. A partial preview never
    /// counts as a result.
    fn image(&mut self, owner: &mut Writer, image: &Image<'_>) -> Result<()> {
        let doc = image.doc;
        let id = if image.partial {
            media::local_id(b'p', self.partials)?
        } else {
            media::local_id(b'm', self.images)?
        };
        let index = self.images;
        let wire_index = match present(doc, image.item, "partial_image_index")? {
            Some(node) if image.partial => doc.unsigned(node)?,
            _ => self.partials,
        };
        let protocol = self.wire.protocol();
        let mut pointer = [0u8; 32];
        let prefix = if image.item == doc.root() {
            ""
        } else {
            pointer_prefix(&mut pointer, "/data", index as usize)?
        };
        match (image.b64, image.url) {
            (Some(_), Some(_)) | (None, None) => return Err(Error::Schema),
            (None, Some(url)) => {
                nonempty(doc, url)?;
                if image.partial {
                    return Err(Error::Schema);
                }
            }
            (Some(b64), None) => {
                nonempty(doc, b64)?;
                let Value::String(text) = doc.node(b64)?.value else {
                    return Err(Error::Schema);
                };
                let scope = Scope {
                    media_id: Some(id),
                    ..Scope::default()
                };
                let mut publisher = Publisher::start_with(
                    &mut self.emitter,
                    owner,
                    scope,
                    |e| {
                        e.bytes(b",\"kind\":\"image\",\"encoding\":\"base64\"")?;
                        if let Some(mime) = mime(image)? {
                            e.bytes(b",\"mime\":")?;
                            mime.write(e)?;
                        }
                        e.bytes(b",\"attributes\":{\"index\":")?;
                        e.unsigned(index)?;
                        if image.partial {
                            e.bytes(b",\"partial_image_index\":")?;
                            e.unsigned(wire_index)?;
                        }
                        image.settings(e)?;
                        e.bytes(b"}")
                    },
                    |e| {
                        // A preview has no `image.result`: its media carries the source record and
                        // the members this codec does not map.
                        if !image.partial {
                            return Ok(());
                        }
                        if let Some((source, event)) = image.sse {
                            sse_provenance(protocol, source, event, e)?;
                        }
                        boundary::original(doc, protocol, &[(image.item, prefix, image.known)], e)
                    },
                )?;
                publisher.collect(&mut self.emitter, owner, |emit| media::decode_base64(doc, text, emit))?;
                publisher.end(&mut self.emitter, owner)?;
            }
        }
        if image.partial {
            self.partials += 1;
            return Ok(());
        }
        self.emitter.emit(
            owner,
            Kind::Operation,
            Scope::default(),
            |e| {
                e.bytes(b",\"kind\":\"image.result\",\"value\":{\"index\":")?;
                e.unsigned(index)?;
                match image.url {
                    Some(url) => {
                        e.bytes(b",\"url\":")?;
                        doc.write(url, e)?;
                        // A URL has no media to carry its type and settings.
                        if let Some(mime) = mime(image)? {
                            e.bytes(b",\"mime\":")?;
                            mime.write(e)?;
                        }
                        let mut settings = false;
                        for name in SETTINGS {
                            if image.pick(name)?.is_some() {
                                settings = true;
                            }
                        }
                        if settings {
                            e.bytes(b",\"attributes\":{\"index\":")?;
                            e.unsigned(index)?;
                            image.settings(e)?;
                            e.bytes(b"}")?;
                        }
                    }
                    None => {
                        e.bytes(b",\"media_id\":")?;
                        e.string(id.as_str())?;
                    }
                }
                if let Some(revised) = present(doc, image.item, "revised_prompt")? {
                    boundary::string(doc, revised)?;
                    e.bytes(b",\"revised_prompt\":")?;
                    doc.write(revised, e)?;
                }
                if let Some((created, node)) = image.created {
                    created.unsigned(node)?;
                    e.bytes(b",\"created_at\":")?;
                    created.write(node, e)?;
                }
                e.bytes(b"}")
            },
            |e| {
                if let Some((source, event)) = image.sse {
                    sse_provenance(protocol, source, event, e)?;
                }
                if let Some(provenance) = image.provenance {
                    let mut offset = 0;
                    while offset < provenance.len() {
                        let bytes = provenance.chunk(offset)?;
                        e.bytes(bytes)?;
                        offset += bytes.len();
                    }
                }
                let fallback = [(image.item, prefix, image.known)];
                boundary::original(doc, protocol, image.original.unwrap_or(&fallback), e)
            },
        )?;
        self.images += 1;
        Ok(())
    }
}

/// The media type of an image: the one the source reports, else the one its format names. An
/// image whose source names neither has none.
enum Mime<'a> {
    Reported(&'a Document, usize),
    Format(&'static str),
}

impl Mime<'_> {
    fn write(&self, e: &mut Encoder<'_, '_>) -> Result<()> {
        match self {
            Self::Reported(doc, node) => doc.write(*node, e),
            Self::Format(mime) => e.string(mime),
        }
    }
}

fn mime<'a>(image: &Image<'a>) -> Result<Option<Mime<'a>>> {
    if let Some(node) = image.pick("mime_type")? {
        boundary::string(image.doc, node)?;
        return Ok(Some(Mime::Reported(image.doc, node)));
    }
    let Some(format) = image.pick("output_format")? else {
        return Ok(None);
    };
    for (name, mime) in [
        ("png", "image/png"),
        ("jpeg", "image/jpeg"),
        ("jpg", "image/jpeg"),
        ("webp", "image/webp"),
    ] {
        if image.doc.string_is(format, name)? {
            return Ok(Some(Mime::Format(mime)));
        }
    }
    Ok(None)
}

fn has_result(doc: &Document, item: usize) -> Result<bool> {
    let Some(result) = present(doc, item, "result")? else {
        return Ok(false);
    };
    boundary::string(doc, result)?;
    Ok(doc.chars(result)?.next_scalar()?.is_some())
}

fn pointer_prefix<'a>(out: &'a mut [u8], parent: &str, index: usize) -> Result<&'a str> {
    use std::io::Write;
    let mut cursor = std::io::Cursor::new(&mut out[..]);
    write!(cursor, "{parent}/{index}").map_err(|_| Error::Limit)?;
    let len = cursor.position() as usize;
    std::str::from_utf8(&out[..len]).map_err(|_| Error::Schema)
}
