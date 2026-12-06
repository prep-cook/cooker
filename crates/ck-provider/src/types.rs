// Source: prep-cook/cooker 546ca49d crates/ck-exec/src/types.rs
//! The execution contract over the internal stream (`docs/EXECUTION-CONTRACT.md`).
//!
//! Every provider module implements [`Execute`] once; the selector in `lib.rs` dispatches to
//! it statically by `Credential::provider`. An executor encodes only a [`ValidatedRequest`]
//! fenced for its own destination, sends it, and hands back an [`Upstream`] whose body a
//! runtime-owned producer decodes into the attempt's response stream (`pipeline`). Executors
//! never write client bytes, parse usage or decide commitment.
//!
//! No executor reaches the stream store: the server resolves each attempt's output reference
//! into the writer and readers below (slice-2-plan §5, D6).
//!
//! No executor reaches the stream store: the server resolves each attempt's output reference
//! into the writer and readers below (slice-2-plan §5, D6).
//!
//! No executor reaches the stream store: the server resolves each attempt's output reference
//! into the writer and readers below (slice-2-plan §5, D6).
//!
//! No executor reaches the stream store: the server resolves each attempt's output reference
//! into the writer and readers below (slice-2-plan §5, D6).

use std::future::Future;

use crate::codec::event::Identity;
use crate::codec::{Capability, Fenced, OwnedRequest, ResponseIngress, ValidatedRequest};
use crate::credential::Credential;
use crate::exec::{Caller, ExecError, ResolvedModel, UsageSink};
use bytes::Bytes;
use ck_config::Config;
use ck_data_control::continuation::{NativeBinding, NativeBindingKey};
use ck_stream::{Reader, Writer};
use futures_util::stream::BoxStream;
use http::HeaderMap;

/// One routing attempt: the selected credential and upstream model under the config snapshot
/// taken when the request started.
pub struct Attempt<'a> {
    pub credential: &'a Credential,
    pub cfg: &'a Config,
    /// Upstream model after alias resolution, thinking suffix included.
    pub model: &'a str,
    /// The client's request headers, for routing decisions only (contract G6); the server
    /// fills it on every attempt. Request execution reads `Client::headers`.
    pub headers: &'a HeaderMap,
    /// Capabilities the dispatch loop bound to this attempt; `None` means the registry entry.
    pub resolved_model: Option<&'a ResolvedModel>,
    /// Codec identity of this attempt's response stream (direction `Response`, this attempt's
    /// number), created by the server. The response ingress and a local count publish with it.
    pub identity: Identity,
}

/// Client facts an executor may need besides the request document. Holds client
/// credentials: never log it or forward it wholesale.
pub struct Client<'a> {
    pub caller: &'a Caller,
    pub headers: &'a HeaderMap,
    /// Matched route template (Go `request_path`), or the URI path when none matched.
    pub route: &'a str,
    /// The route's `alt` query value (Go `opts.Alt`), for executors whose upstream URL carries
    /// it; `None` when the client sent none.
    pub alt: Option<&'a str>,
    /// Whether the route itself asks for a stream, as a Gemini `:streamGenerateContent` or
    /// `:generateContent` action does; `None` when only the body's `stream` member says so.
    pub streaming: Option<bool>,
    /// Session key for affinity and provider session identity (`crate::session`).
    pub session: Option<&'a str>,
    /// Long-lived execution session of the transport that owns one (Responses WebSocket).
    pub execution_session: Option<&'a str>,
    /// Derived session (`ctx:v1:<sha256>`), set only when no explicit session exists.
    pub derived_session: Option<&'a str>,
    /// Request-side usage facts and upstream capture (contract §3, G4). An executor calls only
    /// `request`, `upstream_model`, `claude_cache`, `delegated_executor`, `round_trip_started`,
    /// `first_byte` and the capture calls; response usage comes from the canonical stream, never `response_*`.
    pub usage: &'a UsageSink,
    /// The client's body as the server received it. Executors encode the fenced view for
    /// upload; AI Studio and Meta also read original request policy that is not kept there.
    /// Only the Claude OAuth cloak or Claude Code identity (contract G5) shapes an upload
    /// directly from these bytes.
    pub original: &'a [u8],
}

/// The wire contract for Gemini generation on this attempt.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum GeminiWire {
    Canonical,
    ForcedAliasNoAlt,
}

/// The request handle an attempt executes. [`Request::validated`] is this attempt's fence: the
/// client request view re-fenced against the attempt's own destination (`RequestFence::end`),
/// so request egress encodes only what that destination accepted. Its `view()` is also the
/// request view client response egress reads (the Responses echo of `tools`), which never
/// authorizes encoding.
pub struct Request<'a> {
    pub(crate) validated: Validated<'a>,
    pub client: Client<'a>,
    pub(crate) native: Option<&'a NativeAttempt>,
    pub(crate) native_lookup: Option<&'a NativeBindingLookup<'a>>,
    native_storage: Option<&'a NativeStorage<'a>>,
    resend: Option<&'a (dyn Fn() -> bool + Sync)>,
    pub(crate) reply_limit: Option<usize>,
    pub(crate) gemini_wire: GeminiWire,
}

// One per attempt on the stack; boxing `Fenced` would add an allocation per attempt.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Validated<'a> {
    Borrowed(ValidatedRequest<'a>),
    Owned(Fenced),
    Released,
}

impl<'a> Request<'a> {
    /// A request whose fenced view the caller keeps.
    pub fn new(validated: ValidatedRequest<'a>, client: Client<'a>) -> Self {
        Self {
            validated: Validated::Borrowed(validated),
            client,
            resend: None,
            native: None,
            native_lookup: None,
            native_storage: None,
            reply_limit: None,
            gemini_wire: GeminiWire::Canonical,
        }
    }

    /// A request that owns its fenced document, so the executor can [`Self::release`] it.
    pub fn owned(fenced: Fenced, client: Client<'a>) -> Self {
        Self {
            validated: Validated::Owned(fenced),
            client,
            resend: None,
            native: None,
            native_lookup: None,
            native_storage: None,
            reply_limit: None,
            gemini_wire: GeminiWire::Canonical,
        }
    }

    pub fn with_gemini_wire(mut self, wire: GeminiWire) -> Self {
        self.gemini_wire = wire;
        self
    }

    /// Bounds this private exchange's body before its ingress or an error-body reader consumes it.
    pub fn with_reply_limit(mut self, limit: Option<usize>) -> Self {
        self.reply_limit = limit;
        self
    }

    /// Recheck live credential admission before an adapter dispatches a second physical
    /// request within this attempt. The original selection and config remain fixed.
    pub fn with_resend_fence(mut self, live: &'a (dyn Fn() -> bool + Sync)) -> Self {
        self.resend = Some(live);
        self
    }

    pub(crate) fn can_resend(&self) -> bool {
        self.resend.is_none_or(|live| live())
    }

    /// This attempt's fence.
    ///
    /// # Panics
    ///
    /// After [`Self::release`]: an executor releases the document only once it reads it no more.
    pub fn validated(&self) -> ValidatedRequest<'_> {
        match &self.validated {
            Validated::Borrowed(validated) => *validated,
            Validated::Owned(fenced) => fenced.validated(),
            Validated::Released => panic!("the request document was released"),
        }
    }

    /// Frees an owned request document. An executor calls it once the upload is encoded and
    /// before it waits for the upstream, so a request waiting for its first byte holds no
    /// decoded copy of itself (the request stream keeps the records).
    pub fn release(&mut self) {
        self.validated.release();
    }

    /// The owned request document, unless the executor released it.
    pub fn into_request(self) -> Option<OwnedRequest> {
        match self.validated {
            Validated::Owned(fenced) => Some(fenced.into_request()),
            Validated::Borrowed(_) | Validated::Released => None,
        }
    }
}

impl Validated<'_> {
    /// [`Request::release`], callable while the request's client facts are borrowed.
    pub(crate) fn release(&mut self) {
        if matches!(self, Self::Owned(_)) {
            *self = Self::Released;
        }
    }
}

/// Request-local facts for an eligible native HTTP attempt. The provider can only write
/// an observation. Flow decides whether the completed attempt may publish it.
#[derive(Default)]
pub struct NativeAttempt {
    pub allow_storage: bool,
    /// Opaque admission namespace used to reconstruct xAI's implicit session.
    pub session_scope: String,
    pub observation: std::sync::Arc<std::sync::Mutex<NativeObservation>>,
}

#[derive(Default)]
pub enum NativeObservation {
    #[default]
    None,
    Stored(NativeBinding),
    Repair {
        missing_echo: bool,
        rejected: Option<std::sync::Arc<NativeBinding>>,
    },
}

// The provider resolves the actual wire target; Flow authorizes access to its index
// and owns storage capability decisions, which are not binding identities.
type NativeBindingLookup<'a> = dyn Fn(NativeBindingKey) -> Option<std::sync::Arc<NativeBinding>> + Sync + 'a;
type NativeStorage<'a> = dyn Fn([u8; 32], bool) -> bool + Sync + 'a;

impl<'a> Request<'a> {
    pub fn with_native(
        mut self,
        native: Option<&'a NativeAttempt>,
        lookup: Option<&'a NativeBindingLookup<'a>>,
        storage: &'a NativeStorage<'a>,
    ) -> Self {
        self.native = native;
        self.native_lookup = lookup;
        self.native_storage = Some(storage);
        self
    }

    pub(crate) fn native_storage(&self, target: [u8; 32], confirm: bool) -> bool {
        self.native_storage.is_some_and(|decide| decide(target, confirm))
    }
}

/// The two streams one attempt writes.
pub struct Streams<'w> {
    /// The exchange's request stream. The fenced document belongs to it, so request egress
    /// encodes the upstream body into its scratch; every attempt's upload is charged to it.
    pub request: &'w mut Writer,
    /// This attempt's fresh response stream, created with `Store::create_dependent(request)`
    /// so its records and metadata charge the exchange quota. The response ingress is
    /// created on it.
    pub response: &'w mut Writer,
    /// A reader of `response` from its start, for the response ingress (which reads back
    /// what it published); resolved by the caller from the attempt's output reference.
    pub published: Reader,
}

/// The readers of one attempt's response stream from its start that [`crate::pipeline::start`]
/// needs, resolved by the caller (which owns the stream store) from the attempt's output
/// reference: the producer's own, and the response ingress's.
pub struct ResponseReaders {
    pub producer: Reader,
    pub ingress: Reader,
}

/// Upstream response bytes in network order. An `Err` item is terminal. Chunks are passed
/// on as read and never collected into one body.
pub type Body = BoxStream<'static, Result<Bytes, ExecError>>;

/// An upstream that answered with a success status. The runtime producer feeds `body`
/// into `ingress`, which publishes canonical events to the attempt's writer.
pub struct Upstream<I> {
    pub status: u16,
    /// Upstream headers; the server decides which, if any, reach the client.
    pub headers: HeaderMap,
    pub body: Body,
    /// Response decoder for this upstream's protocol, bound to the attempt's writer.
    pub ingress: I,
}

/// A token count. Only the upstream counts: a destination without a token-counting endpoint
/// refuses with [`crate::pipeline::local_count_refused`] (no local tokenizer, task 4.7).
pub enum Counted<I> {
    /// The upstream counted; its response ingress publishes the canonical `count_tokens`.
    Upstream(Upstream<I>),
}

/// A provider's execution. Implementations hold no per-request state; one value serves
/// every credential of its providers.
///
/// Errors: every `Err` is an attempt failure whose `ExecError::scope` drives failover and
/// cooldown; it happens before any byte of this attempt reaches the client.
pub trait Execute: Send + Sync {
    /// Destination capability; distinct policies use distinct `Capability::destination` keys.
    type Capability: Capability + Send + Sync;
    /// Response ingress of the upstream protocol; a provider speaking several is an enum.
    type Ingress: ResponseIngress + Send + 'static;

    /// The capability `credential` and `model` reach. Pure: no network, no preparation.
    fn capability(&self, attempt: &Attempt<'_>) -> Self::Capability;

    /// Encodes `request` with the destination's request egress into `streams.request`
    /// scratch, creates the response ingress on `streams.response`, sends the request and
    /// returns when the upstream answered. Covers `Operation::Generate`, and the media and
    /// alpha search operations for a capability that admits them (`Capability::admits`).
    fn execute(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
    ) -> impl Future<Output = Result<Upstream<Self::Ingress>, ExecError>> + Send;

    /// [`Self::execute`] for `Operation::CountTokens`: the destination's own count, or the
    /// refusal of a destination without one. A count is never generation usage.
    fn count_tokens(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
    ) -> impl Future<Output = Result<Counted<Self::Ingress>, ExecError>> + Send;

    /// [`Self::execute`] for `Operation::Compact`: the provider's native compact only; the
    /// capability refuses compact where none exists, never substituting a summary.
    fn compact(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
    ) -> impl Future<Output = Result<Upstream<Self::Ingress>, ExecError>> + Send;
}

/// `statusErr{code, msg}`: no retry hint, no headers; an empty message reads `status N`.
pub(crate) fn status_err(status: u16, message: impl Into<Bytes>) -> ExecError {
    let mut body: Bytes = message.into();
    if body.is_empty() {
        body = Bytes::from(format!("status {status}"));
    }
    ExecError {
        status,
        scope: crate::upstream::scope_for(status),
        body,
        headers: Box::default(),
        retry_after: None,
        direct: false,
        addon: None,
        upstream: false,
    }
}
