//! Boundary codecs for the internal stream. No provider execution or pair dispatch.
//!
//! # Protocol contract
//!
//! Each protocol implements four independent roles: [`RequestIngress`],
//! [`RequestEgress`], [`ResponseIngress`] and [`ResponseEgress`]. Buffered JSON is
//! a body encoding, not a separate semantic pipeline. [`Operation`] includes
//! generation, count, compact, one-shot media and alpha search; a protocol without an
//! operation rejects it. Live sessions have no operation: see [`live`].
//! Count results never become generation usage, and compact is never a summary
//! substitute.
//!
//! Ingress consumes leased mapped spans through [`source::Source`]. Scanners keep
//! coordinates and bounded metadata, not body-sized strings or JSON values.
//! Unknown fields retain their source positions, nesting, scalar types and order;
//! unknown SSE records retain all fields. A wire `x_ck` is provenance, never a
//! trusted envelope or media registration. Protocol modules emit the internal stream
//! grammar; only a trusted internal reader interprets envelopes.
//! Use [`event::Emitter`] for canonical publication: it owns trusted identity,
//! sequence, request-end fencing and terminal state. Protocol codecs own payload
//! schema and choice/item/tool/media lifecycle validation.
//!
//! Request ingress validates complete syntax and protocol schema before asking
//! the destination [`Capability`] validator to inspect **every** mapped semantic:
//! model/operation, roles/content, tool declarations/choice/history linkage,
//! replay, cache directives, sampling/limits, output schema/modalities, session
//! controls and provider parameters. Unknown provenance alone is not a rejection.
//! [`ValidatedRequest`] is the execution fence: upstream request encoding accepts
//! no unfinished request. A failed fence emits no `request.end` or success.
//!
//! Response ingress splits choices and parts in source order, keeps independent
//! lifecycle state, forwards tool argument fragments immediately and publishes
//! only complete SSE/JSON records. Usage snapshots replace supplied fields;
//! missing/null counts are not zero. Only canonical `x_ck.usage` is accounting
//! authority. Final snapshots reconcile rather than replay content. EOF is not
//! success: protocol completion plus closed choices/tools/media is required.
//!
//! Response egress alone projects destination losses and decides deliverability.
//! Suppressed metadata produces no bytes. Unknown data reaches this boundary;
//! emit it at its native location/carrier or report a content-free diagnostic.
//! Buffered output and final snapshots read retained positions, never accumulate
//! payloads on the heap. Encoded output is built on mapped storage.
//!
//! # Storage integration
//!
//! Sources and scanners bind to one writer, including empty inputs. Raw input
//! and external encoded output use unpublished scratch leases; canonical events
//! alone enter the publication log. All metadata capacity reserves permits from
//! that writer's quota before allocation. Scratch drops independently; never
//! release a response prefix to reclaim parser input.

pub mod anthropic;
pub mod audio;
pub mod chat;
pub(crate) mod client_tools;
pub mod document;
pub mod encode;
pub mod event;
#[path = "gemini/boundary.rs"]
pub mod gemini;
pub mod identity;
pub mod images;
pub mod interactions;
pub mod internal;
pub mod json;
pub mod live;
pub mod media;
pub mod pieces;
pub mod provenance;
pub mod responses;
pub mod search;
pub mod source;
pub mod sse;
pub(crate) mod summary;
pub mod table;
pub mod usage;
pub mod video;

use ck_stream::{ScratchLease, Writer};

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Content-free failures. Boundary owners map client syntax errors to 400,
/// client size errors to 413, upstream syntax errors to terminal upstream errors,
/// and allocation/quota failures to resource errors without provider failover.
#[derive(Debug)]
pub enum Error {
    Storage(ck_stream::Error),
    Position,
    EventTooLarge,
    Limit,
    Utf8,
    Json,
    DuplicateKey,
    Truncated,
    Closed,
    Schema,
    Unsupported,
    UnsupportedParameter(&'static str),
    /// A format the client protocol does not support, refused after source selection.
    UnsupportedClientFormat,
    /// A generation request carries no output limit and the destination has no default to
    /// send for it (Anthropic `max_tokens`). Refused like `Schema`, but the dispatch loop
    /// names the missing setting and the client gets the destination's own wording.
    MaxTokensRequired,
    Destination,
}

impl From<ck_stream::Error> for Error {
    fn from(error: ck_stream::Error) -> Self {
        Self::Storage(error)
    }
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Self::UnsupportedParameter(name) = self {
            return write!(f, "{name} is not supported by this model's API");
        }
        f.write_str(match self {
            Self::Storage(_) => "codec storage failure",
            Self::Position => "invalid codec position",
            Self::EventTooLarge => "boundary event exceeds its byte limit",
            Self::Limit => "codec limit exceeded",
            Self::Utf8 => "invalid textual UTF-8",
            Self::Json => "invalid JSON",
            Self::DuplicateKey => "duplicate JSON key",
            Self::Truncated => "incomplete boundary input",
            Self::Closed => "codec is closed",
            Self::Schema => "invalid protocol schema",
            Self::Unsupported | Self::UnsupportedParameter(_) | Self::UnsupportedClientFormat => {
                "unsupported request semantics"
            }
            Self::MaxTokensRequired => "max_tokens is required",
            Self::Destination => "request validated for another destination",
        })
    }
}
impl std::error::Error for Error {}

/// The request's operation (`X.operation`). Live sessions
/// have none: their messages are forwarded as received (`live`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Operation {
    Generate,
    CountTokens,
    Compact,
    /// One-shot media.
    Media(Media),
    /// Codex alpha search (`alpha_search`, `crate::search`).
    AlphaSearch,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Media {
    ImageGenerate,
    ImageEdit,
    /// A poll of a deferred image job (xAI).
    ImageRetrieve,
    /// Bounded speech (TTS).
    Speech,
    Transcription,
    VideoCreate,
    VideoEdit,
    VideoExtend,
    VideoRetrieve,
    /// Download of a finished video's bytes.
    VideoContent,
    /// Start a native xAI deferred Chat completion or poll its result.
    ChatDeferredCreate,
    ChatDeferredRetrieve,
}
impl Operation {
    /// The `request.start` operation string.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Generate => "generate",
            Self::CountTokens => "count_tokens",
            Self::Compact => "compact",
            Self::Media(Media::ImageGenerate) => "image_generate",
            Self::Media(Media::ImageEdit) => "image_edit",
            Self::Media(Media::ImageRetrieve) => "image_retrieve",
            Self::Media(Media::Speech) => "speech",
            Self::Media(Media::Transcription) => "transcription",
            Self::Media(Media::VideoCreate) => "video_create",
            Self::Media(Media::VideoEdit) => "video_edit",
            Self::Media(Media::VideoExtend) => "video_extend",
            Self::Media(Media::VideoRetrieve) => "video_retrieve",
            Self::Media(Media::VideoContent) => "video_content",
            Self::Media(Media::ChatDeferredCreate) => "chat_deferred_create",
            Self::Media(Media::ChatDeferredRetrieve) => "chat_deferred_retrieve",
            Self::AlphaSearch => "alpha_search",
        }
    }

    /// Generate, CountTokens and Compact: the operations of the text-generation codecs.
    pub const fn is_text(self) -> bool {
        matches!(self, Self::Generate | Self::CountTokens | Self::Compact)
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BodyMode {
    Buffered,
    Streaming,
}

/// The normalized logical request, addressed through mapped JSON positions.
/// Authentication, transport secrets and routing credentials never belong here.
#[derive(Clone, Copy)]
pub struct RequestView<'a> {
    pub document: &'a document::Document,
    pub media: &'a media::Registry,
    pub operation: Operation,
}

/// Destination-specific complete-request validation, not a source allowlist.
pub trait Capability {
    /// Unique key for the destination capability policy; distinct policies must
    /// not share a key, even when they use the same wire protocol.
    fn destination(&self) -> &'static str;
    /// Whether this destination validates `operation` at all; the fence refuses any other
    /// with [`Error::Unsupported`] before [`Self::validate`]. The text operations by default,
    /// so a text capability never admits a media or search request by omission.
    fn admits(&self, operation: Operation) -> bool {
        operation.is_text()
    }
    fn validate(&self, request: RequestView<'_>) -> Result<()>;
    /// Keep the attempt's Messages policy with the fence, including across ownership transfer.
    fn anthropic_web_search(&self) -> bool {
        false
    }
    fn anthropic_sampling(&self) -> Option<anthropic::request::Sampling> {
        None
    }
    fn anthropic_budget(&self) -> anthropic::request::Budget {
        anthropic::request::Budget::Unknown
    }
}

/// Constructed only after complete syntax and destination capability validation.
/// This token authorizes encoding, not network execution or authentication.
#[derive(Clone)]
pub struct ValidatedRequest<'a> {
    view: RequestView<'a>,
    destination: &'static str,
    pub(crate) anthropic_web_search: bool,
    pub(crate) anthropic_sampling: Option<anthropic::request::Sampling>,
    pub(crate) anthropic_budget: anthropic::request::Budget,
}
impl<'a> ValidatedRequest<'a> {
    pub fn view(&self) -> RequestView<'a> {
        self.view
    }
    pub fn destination(&self) -> &'static str {
        self.destination
    }
    /// The view, for a request egress encoding for `destination`. A request validated against
    /// [`ClientCapability`] is refused whatever the egress's key, so it never reaches an upstream.
    pub fn for_destination(&self, destination: &str) -> Result<RequestView<'a>> {
        if self.destination == CLIENT || self.destination != destination {
            return Err(Error::Destination);
        }
        Ok(self.view)
    }
}

/// A request document an attempt owns: the client's, handed over by its request ingress, or
/// one rebuilt from the exchange's request stream (`chat::request::read_request`).
pub struct OwnedRequest {
    pub document: document::Document,
    pub media: media::Registry,
    pub operation: Operation,
}
impl OwnedRequest {
    pub fn view(&self) -> RequestView<'_> {
        RequestView {
            document: &self.document,
            media: &self.media,
            operation: self.operation,
        }
    }
    /// Keeps this request with the destination `fence` validated its view for. Only a
    /// [`ValidatedRequest`] names a destination, so the result is as fenced as the borrowed
    /// one; on refusal the request comes back for another destination.
    pub fn fence(
        self,
        fence: impl for<'v> FnOnce(RequestView<'v>) -> Result<ValidatedRequest<'v>>,
    ) -> std::result::Result<Fenced, Box<(Error, Self)>> {
        match fence(self.view()).map(|v| {
            (
                v.destination,
                v.anthropic_budget,
                v.anthropic_sampling,
                v.anthropic_web_search,
            )
        }) {
            Ok((destination, anthropic_budget, anthropic_sampling, anthropic_web_search)) => Ok(Fenced {
                request: self,
                destination,
                anthropic_budget,
                anthropic_sampling,
                anthropic_web_search,
            }),
            Err(error) => Err(Box::new((error, self))),
        }
    }
}

/// An [`OwnedRequest`] validated for one destination: an owned [`ValidatedRequest`].
pub struct Fenced {
    request: OwnedRequest,
    destination: &'static str,
    anthropic_budget: anthropic::request::Budget,
    anthropic_sampling: Option<anthropic::request::Sampling>,
    anthropic_web_search: bool,
}
impl Fenced {
    pub fn validated(&self) -> ValidatedRequest<'_> {
        ValidatedRequest {
            view: self.request.view(),
            destination: self.destination,
            anthropic_budget: self.anthropic_budget.clone(),
            anthropic_web_search: self.anthropic_web_search,
            anthropic_sampling: self.anthropic_sampling,
        }
    }
    pub fn into_request(self) -> OwnedRequest {
        self.request
    }
}

/// [`ClientCapability`]'s destination key.
pub const CLIENT: &str = "client";

/// Decoded bytes in a full custom `data` chunk: 49,152 base64 bytes, a multiple of 3 so only
/// the last chunk of an object carries base64 padding.
pub const DATA_CHUNK_BYTES: usize = 36_864;

/// The capability the client fence closes against. It adds no check to the
/// fence's own document and media checks, and no request egress encodes a request validated
/// against it: every attempt re-fences the view for its own destination first.
pub struct ClientCapability;
impl Capability for ClientCapability {
    fn destination(&self) -> &'static str {
        CLIENT
    }
    fn admits(&self, _: Operation) -> bool {
        true
    }
    fn validate(&self, _: RequestView<'_>) -> Result<()> {
        Ok(())
    }
}

/// The creation time of an answer whose source names none, so that clients do not read the
/// epoch. Read it once per answer and outside encoder closures, which run more than once.
pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Safe client message for an upstream deadline, without the operator's deadline details.
pub fn upstream_timeout_message(status: u64) -> Option<&'static str> {
    (status == 504).then_some("Upstream timed out")
}

/// Publishes a sanitized failure with its status and scope.
pub(crate) fn upstream_failure(
    emitter: &mut event::Emitter,
    owner: &mut Writer,
    status: u16,
    scope: &'static str,
) -> Result<()> {
    upstream_failure_with(emitter, owner, status, scope, None)
}

pub(crate) fn upstream_failure_with(
    emitter: &mut event::Emitter,
    owner: &mut Writer,
    status: u16,
    scope: &'static str,
    reported: Option<&crate::reported_error::ReportedError>,
) -> Result<()> {
    emitter.emit(
        owner,
        event::Kind::Error,
        event::Scope::default(),
        |e| {
            let timeout = upstream_timeout_message(u64::from(status));
            if timeout.is_none() {
                e.bytes(b",\"code\":\"stream.invalid_input\"")?;
            }
            e.bytes(b",\"status\":")?;
            e.unsigned(u64::from(status))?;
            e.bytes(b",\"message\":")?;
            e.string(timeout.unwrap_or("Invalid boundary input"))?;
            e.bytes(b",\"scope\":")?;
            e.string(scope)?;
            reported.map_or(Ok(()), |detail| detail.write(e))
        },
        |_| Ok(()),
    )?;
    Ok(())
}

/// A failed or completed fence cannot be retried with a weaker destination.
#[derive(Default)]
pub struct RequestFence {
    closed: bool,
}
impl RequestFence {
    pub fn end<'a>(&mut self, request: RequestView<'a>, destination: &impl Capability) -> Result<ValidatedRequest<'a>> {
        if self.closed {
            return Err(Error::Closed);
        }
        self.closed = true;
        if !destination.admits(request.operation) {
            return Err(Error::Unsupported);
        }
        request.media.validate_document(request.document)?;
        request.document.check_live()?;
        destination.validate(request)?;
        Ok(ValidatedRequest {
            view: request,
            destination: destination.destination(),
            anthropic_web_search: destination.anthropic_web_search(),
            anthropic_sampling: destination.anthropic_sampling(),
            anthropic_budget: destination.anthropic_budget(),
        })
    }
}

pub trait RequestIngress {
    /// Deadline for the oldest ready payload still awaiting publication, or none.
    /// The owner must schedule `flush` even while input is idle, and recheck this
    /// after every advance/flush. Later input must not postpone an existing deadline.
    /// Deadlines and collection delays read the owner's store clock, [`Writer::now`].
    fn flush_deadline(&self) -> Option<std::time::Instant>;

    /// Publish ready payload without completing the request or an open media object.
    /// May be called before the deadline; empty advance has the same flush contract.
    fn flush(&mut self, owner: &mut Writer) -> Result<()> {
        self.advance(owner, &[])
    }

    fn advance(&mut self, owner: &mut Writer, bytes: &[u8]) -> Result<()>;
    fn finish<'a>(&'a mut self, owner: &mut Writer, destination: &impl Capability) -> Result<ValidatedRequest<'a>>;
}
pub trait RequestEgress {
    fn encode(&self, request: &ValidatedRequest<'_>, output: &mut Writer) -> Result<ScratchLease>;
}
#[derive(Clone, Copy, Debug)]
pub struct AcceptedNativeStream(pub(crate) ());
#[derive(Clone, Copy, Debug)]
pub struct ExplicitProtocolError(pub(crate) ());

pub trait ResponseIngress {
    fn accepted_native_stream(&self) -> Option<AcceptedNativeStream> {
        None
    }
    fn explicit_protocol_error(&self) -> Option<ExplicitProtocolError> {
        None
    }
    /// Deadline for the oldest ready payload still awaiting publication, under the
    /// `RequestIngress::flush_deadline` contract. A codec that publishes every read holds none.
    fn flush_deadline(&self) -> Option<std::time::Instant> {
        None
    }

    /// Publish ready payload without completing the response or an open media object.
    /// May be called before the deadline; empty advance has the same flush contract.
    fn flush(&mut self, owner: &mut Writer) -> Result<()> {
        self.advance(owner, &[])
    }

    fn advance(&mut self, owner: &mut Writer, bytes: &[u8]) -> Result<()>;
    fn finish(&mut self, owner: &mut Writer) -> Result<()>;

    /// Ends an incomplete response after its upstream body failed, without completing it:
    /// publishes what the ingress holds in arrival order, as on any failure, then the canonical
    /// upstream failure with `status` and the `error` event `scope`. `Closed` once the ingress
    /// published its terminal record or failed.
    fn fail(&mut self, owner: &mut Writer, status: u16, scope: &'static str) -> Result<()>;

    fn body_failed(&mut self, owner: &mut Writer, error: &crate::exec::ExecError) -> Result<()> {
        self.fail(owner, error.status, "upstream")
    }
}
pub trait ResponseEgress {
    fn advance(
        &mut self,
        owner: &mut Writer,
        input: ck_stream::Lease,
        output: impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()>;
    fn finish(&mut self) -> Result<()>;
}
