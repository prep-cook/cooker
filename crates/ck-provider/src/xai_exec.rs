//! The xAI executor over the internal stream.
//!
//! Generation always streams upstream: `/responses` with `stream: true` under the chat base
//! URL, through the Responses request egress; the upstream body passes xAI's line rules
//! (`xai_events`) into the Responses response ingress. A native compact goes buffered to
//! `/responses/compact` on the official API. A token count is local: xAI's API counts no
//! Responses request. The executor shapes its own encoded upload, never the client body
//! (`xai_shape`), with the payload rules last. Compaction triggers are sent to xAI as
//! ordinary generation input; only xAI performs compaction.

use std::borrow::Cow;

use crate::codec::document::{Document, Value};
use crate::codec::event::Identity;
use crate::codec::responses::request::{Egress, validate_xai};
use crate::codec::responses::response::Ingress;
use crate::codec::{self, BodyMode, Capability, Operation, RequestEgress, RequestView};
use crate::exec::{ExecError, FailureScope};
use crate::format::Format;
use crate::json::{self as gj, Kind};
use crate::thinking::parse_suffix;
use bytes::Bytes;
use ck_config::Config;
use ck_stream::ScratchLease;
use sha2::{Digest, Sha256};

use crate::native_responses::{self, Alternate, Target, Wire};

use crate::openai_compat_http::{self as wire, GoHeaders};
use crate::types::{Attempt, Counted, Execute, Request, Streams, Upstream};
use crate::xai::MAX_LINE;
use crate::xai::{self, XaiExecutor};
use crate::xai_events::{Compaction, Events, XaiIngress};
use crate::xai_request::Prepared;
use crate::xai_response::{self as response, text};
use crate::xai_shape::{self as shape, Inbound};

/// The capability key of xAI credentials.
pub const DESTINATION: &str = "xai";

/// Responses generation, its token count, the Responses native compact, and images, speech and
/// video jobs (`xai_media`).
pub struct XaiCapability;

impl Capability for XaiCapability {
    fn destination(&self) -> &'static str {
        DESTINATION
    }

    fn admits(&self, operation: Operation) -> bool {
        match operation {
            Operation::Media(_) => true,
            operation => operation.is_text(),
        }
    }

    fn validate(&self, view: RequestView<'_>) -> codec::Result<()> {
        match view.operation {
            Operation::Generate | Operation::Compact => validate_xai(view),
            // A count is valid exactly when the generation it projects is.
            Operation::CountTokens => validate_xai(RequestView {
                operation: Operation::Generate,
                ..view
            }),
            Operation::Media(media) => crate::xai_media::check(view, media),
            Operation::AlphaSearch => Err(codec::Error::Unsupported),
        }
    }
}

/// Member `name` of `node` when `node` is an object.
pub(crate) fn object_member(doc: &Document, node: usize, name: &str) -> codec::Result<Option<usize>> {
    if !matches!(doc.node(node)?.value, Value::Object) {
        return Ok(None);
    }
    doc.member(node, name)
}

/// The Responses ingress of one generation, which ends on the `[DONE]` sentinel.
fn generation_ingress(response: &mut ck_stream::Writer, identity: Identity) -> Result<Ingress, ExecError> {
    let mut ingress = Ingress::new(
        response,
        identity,
        Operation::Generate,
        BodyMode::Streaming,
        MAX_LINE as u64,
    )
    .map_err(encoding)?;
    ingress.done_sentinel();
    Ok(ingress)
}

impl Execute for XaiExecutor {
    type Capability = XaiCapability;
    type Ingress = XaiIngress;

    fn capability(&self, _attempt: &Attempt<'_>) -> XaiCapability {
        XaiCapability
    }

    async fn execute(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
    ) -> Result<Upstream<XaiIngress>, ExecError> {
        if let Operation::Media(media) = request.validated().view().operation {
            return self.serve_media(attempt, request, streams, media).await;
        }
        let (upload, mark) = encode_generation(request, streams.request)?;
        let call = Call::new(attempt, request)?;
        let mut prepared = call.shape(&upload, Some(&self.replay), true, Format::Codex)?;
        call.report(&prepared.body);
        let headers = call.headers(&prepared.session_id, true, true);
        let shaped = std::mem::take(&mut prepared.body);
        let input_hash = mark.map(|_| Sha256::digest(gj::get(&shaped, "input").raw()));
        let shaped_key = mark.map(|_| native_responses::native_key(Sha256::new(), &prepared.base_model, &shaped));
        let mut body = call.rules(Format::Codex, &upload, shaped)?;
        let url = self.url(xai::endpoint(&xai::chat_base_url(attempt.credential), "/responses"));
        let model = gj::get(&body, "model").str().into_owned();
        let (alternate_headers, alternate_body) = mark
            .and_then(|_| call.history_session(&upload, &prepared, &headers, &body))
            .unzip();
        let wire = Wire::prepare(
            request,
            attempt,
            Target {
                endpoint: &url,
                headers: &headers,
                provider: xai::PROVIDER,
                model: &model,
                entry_enabled: !attempt
                    .credential
                    .attributes
                    .contains_key("native_continuation_disabled"),
                explicit_off: true,
            },
            &mut body,
            alternate_headers
                .as_ref()
                .zip(alternate_body)
                .map(|(headers, body)| Alternate { headers, body }),
            |input| {
                if input_hash? != Sha256::digest(input) {
                    return None;
                }
                xai_delta(&call, &upload, mark?, shaped_key?, &prepared.base_model)
            },
        )
        .map_err(encoding)?;
        let mut ingress = generation_ingress(streams.response, attempt.identity)?;
        let stream = request
            .client
            .streaming
            .unwrap_or_else(|| gj::get(request.client.original, "stream").bool());
        // Attach once before the xAI wrapper adds its baseline reasoning-replay observer.
        // The buffered public framing still consumes the terminal echo and reported usage.
        let headers = if wire.uses_alternate {
            alternate_headers.unwrap_or(headers)
        } else {
            headers
        };
        let upstream = match self.send(&call, url, headers, body).await {
            Ok(upstream) => upstream,
            Err(error) => {
                wire.refused(request.native, error.status, &error.body);
                return Err(error);
            }
        };
        wire.observe(request.native, &mut ingress, stream);
        let events = Events::new(ingress, prepared, self.replay.clone(), &upload);
        Ok(Upstream {
            status: upstream.status,
            headers: upstream.headers,
            body: upstream.body,
            ingress: XaiIngress::Generate(Box::new(events)),
        })
    }

    /// `countXAIInputTokens` over the body generation would send.
    async fn count_tokens(
        &self,
        _attempt: &Attempt<'_>,
        _request: &mut Request<'_>,
        _streams: Streams<'_>,
    ) -> Result<Counted<XaiIngress>, ExecError> {
        Err(crate::pipeline::local_count_refused())
    }

    /// `executeCompactRequest` on the official API; a success clears the session's replay.
    async fn compact(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
    ) -> Result<Upstream<XaiIngress>, ExecError> {
        let upload = encode(&request.validated(), false, streams.request)?;
        let previous = text(&gj::get(&upload, "previous_response_id"));
        let call = Call::new(attempt, request)?;
        let mut prepared = call.shape(&upload, Some(&self.replay), false, Format::OpenAIResponse)?;
        let body = shape::compact_body(std::mem::take(&mut prepared.body), &previous);
        call.report(&body);
        let body = call.rules(Format::OpenAIResponse, &upload, body)?;
        let headers = call.headers(&prepared.session_id, false, false);
        let url = self.url(xai::endpoint(
            &xai::compact_base_url(attempt.credential),
            "/responses/compact",
        ));
        let ingress = Ingress::new(
            streams.response,
            attempt.identity,
            Operation::Compact,
            BodyMode::Buffered,
            MAX_LINE as u64,
        )
        .map_err(encoding)?;
        let scope = prepared.replay_scope;
        let upstream = self.send(&call, url, headers, body).await?;
        Ok(Upstream {
            status: upstream.status,
            headers: upstream.headers,
            body: upstream.body,
            ingress: XaiIngress::Compact(Box::new(Compaction {
                ingress,
                replay: scope.valid().then(|| (self.replay.clone(), scope)),
            })),
        })
    }
}

impl XaiExecutor {
    /// Posts `body` to `url` through the credential's client; a non-2xx answer is the
    /// attempt's failure with `xaiStatusErr`'s status and retry hint and the upstream's body
    /// and headers as received. The request, the answer's metadata and every body chunk go
    /// to the capture, and the round trip and first byte to the usage tracker.
    async fn send(
        &self,
        call: &Call<'_>,
        url: String,
        headers: GoHeaders,
        body: Vec<u8>,
    ) -> Result<wire::Upstream, ExecError> {
        // Refused before anything is sent, so the token never reaches a host the url crate
        // reads differently from Go.
        crate::xai_url::new_request(&url)?;
        if let Some(error) = crate::xai_url::transport_refusal(&url) {
            return Err(error);
        }
        let client = self.clients.for_credential(call.attempt.credential, &call.cfg);
        let usage = call.request.client.usage;
        let (credential, pairs) = (call.attempt.credential, headers.pairs());
        let capture = wire::Capture::on(
            usage.capture().clone(),
            credential,
            xai::PROVIDER,
            &url,
            "POST",
            pairs,
            &body,
        );
        usage.round_trip_started();
        let upstream = wire::send(&client, &url, headers, Bytes::from(body)).await;
        capture.sent(&upstream);
        let mut upstream = xai::track_first_byte(upstream?, usage);
        if (200..300).contains(&upstream.status) {
            upstream.body = capture.stream(upstream.body);
            return Ok(upstream);
        }
        let (status, headers, body) = wire::read_error_body(upstream).await;
        capture.chunk(&body);
        let mut error = response::status_error(status, &body);
        error.body = body;
        error.headers = Box::new(headers);
        Err(error)
    }
}

/// One attempt's facts the upload shaping and the send read; also the WebSocket turn's
/// (`xai_ws`).
pub(crate) struct Call<'r> {
    pub(crate) attempt: &'r Attempt<'r>,
    request: &'r Request<'r>,
    /// The attempt's config, as Go binds it for the credential (`cfg.ForAPIKey()`).
    pub(crate) cfg: Cow<'r, Config>,
    /// The client's protocol.
    source: Format,
    /// The model the client asked for, as payload rules match it.
    requested: String,
}

impl<'r> Call<'r> {
    pub(crate) fn new(attempt: &'r Attempt<'r>, request: &'r Request<'r>) -> Result<Self, ExecError> {
        let document = request.validated().view().document;
        Ok(Self {
            attempt,
            request,
            cfg: xai::scoped(attempt.credential, attempt.cfg),
            source: source(document).map_err(encoding)?,
            requested: requested_model(document).map_err(encoding)?,
        })
    }

    /// The upload shaped for xAI. The upload is already Responses, so it is also the payload,
    /// the original and the apply_patch declarations.
    pub(crate) fn shape(
        &self,
        upload: &[u8],
        store: Option<&crate::xai_replay::Store>,
        stream: bool,
        to: Format,
    ) -> Result<Prepared, ExecError> {
        let client = &self.request.client;
        let inbound = Inbound {
            source: self.source,
            payload_format: Format::OpenAIResponse,
            model: self.attempt.model,
            payload: upload,
            original: upload,
            headers: client.headers,
            resolved: self.attempt.resolved_model,
            execution_session: client.execution_session,
            derived_session: client.derived_session,
            principal: &client.caller.principal,
            credential: Some(&self.attempt.credential.id),
            downstream_websocket: false,
        };
        shape::shape(&inbound, &self.cfg, store, stream, to, required_members(upload), upload)
    }

    /// The current request's implicit id was derived before local history expansion.
    /// For a native delta, recover the id the same first user input originally used.
    /// Do not rewrite an explicit session, a configured header or a payload policy.
    fn history_session(
        &self,
        upload: &[u8],
        prepared: &Prepared,
        headers: &GoHeaders,
        body: &[u8],
    ) -> Option<(GoHeaders, Vec<u8>)> {
        let implicit = shape::derived_session_id(self.request.client.derived_session?);
        if self.source != Format::OpenAIResponse
            || prepared.session_id != implicit
            || gj::get(body, "prompt_cache_key").str() != implicit
            || headers.get("x-grok-conv-id") != Some(implicit.as_str())
            || self
                .attempt
                .credential
                .attributes
                .keys()
                .any(|key| key.eq_ignore_ascii_case("header:x-grok-conv-id"))
            || crate::payload::Rules::of(&self.cfg).has_rules()
        {
            return None;
        }
        let scope = &self.request.native?.session_scope;
        let root = crate::session::derive_id(self.source, upload, scope);
        if root.is_empty() {
            return None;
        }
        let session = shape::derived_session_id(&root);
        if session == implicit {
            return None;
        }
        let headers = self.headers(&session, true, true);
        let body = gj::try_set_str(body, "prompt_cache_key", session.as_bytes()).ok()?;
        Some((headers, body))
    }

    /// The request-side usage facts: the shaped body before the payload rules,
    /// for the reasoning effort, as the old path reports it, and the model xAI should serve.
    pub(crate) fn report(&self, body: &[u8]) {
        let usage = self.request.client.usage;
        usage.request_for(xai::PROVIDER, body);
        usage.upstream_model(&parse_suffix(self.attempt.model).model_name);
    }

    /// The configured payload rules, the last change to the body (Go `finalizePayload`).
    pub(crate) fn rules(&self, protocol: Format, original: &[u8], body: Vec<u8>) -> Result<Vec<u8>, ExecError> {
        let rules = crate::payload::Rules::of(&self.cfg);
        crate::payload::apply(
            &rules,
            &crate::payload::Request {
                target_executor: xai::PROVIDER,
                model: &parse_suffix(self.attempt.model).model_name,
                requested_model: &self.requested,
                protocol: protocol.as_str(),
                from_protocol: self.source.as_str(),
                root: "",
                original,
                request_path: self.request.client.route,
                headers: Some(self.request.client.headers),
            },
            body,
        )
    }

    /// The old path's headers: `applyXAIChatHeaders` for generation, `applyXAIHeaders` for a
    /// compact.
    fn headers(&self, session: &str, stream: bool, chat: bool) -> GoHeaders {
        let (token, _) = xai::creds(self.attempt.credential);
        let client = &self.request.client;
        xai::request_headers(
            self.attempt.credential,
            (&token, stream, session),
            (client.headers, client.session),
            chat,
        )
    }
}

/// Disable remote storage and request encrypted reasoning for replay, without overriding
/// the client's explicit parallel-tool policy.
fn required_members(upload: &[u8]) -> Vec<u8> {
    const SOURCES: &[u8] = b"web_search_call.action.sources";
    let mut body = upload.to_vec();
    if gj::get(&body, "store").kind != Kind::False {
        gj::set_bool(&mut body, "store", false);
    }
    if !gj::get(&body, "parallel_tool_calls").exists() {
        gj::set_bool(&mut body, "parallel_tool_calls", true);
    }
    let include = gj::get(&body, "include");
    let sources = include.is_array()
        && include
            .array()
            .iter()
            .any(|v| v.kind == Kind::String && *v.bytes() == *SOURCES);
    let required = if sources {
        r#"["reasoning.encrypted_content","web_search_call.action.sources"]"#
    } else {
        r#"["reasoning.encrypted_content"]"#
    };
    if include.raw() != required.as_bytes() {
        gj::set_raw(&mut body, "include", required);
    }
    body
}

/// Shape only the new input without injecting locally replayed assistant items.
/// If shaping the tail alone changes the meaning of the envelope, send full history.
fn xai_delta(call: &Call<'_>, upload: &[u8], mark: usize, shaped_key: [u8; 32], model: &str) -> Option<Vec<u8>> {
    let tail = native_responses::native_delta(gj::get(upload, "input").raw(), mark)?;
    let delta = gj::try_set_raw(upload, "input", tail).ok()?;
    let shaped = call.shape(&delta, None, true, Format::Codex).ok()?.body;
    if native_responses::native_key(Sha256::new(), model, &shaped) != shaped_key {
        return None;
    }
    let input = gj::get(&shaped, "input");
    (input.is_array() && !input.array().is_empty()).then(|| input.raw().to_vec())
}

fn encode_generation(
    request: &Request<'_>,
    owner: &mut ck_stream::Writer,
) -> Result<(Vec<u8>, Option<usize>), ExecError> {
    let validated = request.validated();
    let Some(start) = native_responses::input_start(request) else {
        return encode(&validated, true, owner).map(|body| (body, None));
    };
    let egress = Egress {
        destination: DESTINATION,
        upstream_stream: true,
    };
    let (lease, mark) = egress.encode_native(&validated, owner, start).map_err(encoding)?;
    Ok((copy(&lease)?, mark))
}

/// Encodes the fenced request with the Responses request egress; the HTTP client takes the
/// encoded upload as one body.
pub(crate) fn encode(
    request: &codec::ValidatedRequest<'_>,
    stream: bool,
    owner: &mut ck_stream::Writer,
) -> Result<Vec<u8>, ExecError> {
    let egress = Egress {
        destination: DESTINATION,
        upstream_stream: stream,
    };
    copy(&egress.encode(request, owner).map_err(encoding)?)
}

/// The client's protocol.
fn source(doc: &Document) -> codec::Result<Format> {
    let x = doc.required(doc.root(), "x_ck")?;
    let protocol = doc.required(x, "original_protocol")?;
    for (name, format) in [
        ("chat", Format::OpenAI),
        ("responses", Format::OpenAIResponse),
        ("anthropic", Format::Claude),
        ("gemini", Format::Gemini),
    ] {
        if doc.string_is(protocol, name)? {
            return Ok(format);
        }
    }
    Err(codec::Error::Schema)
}

/// The request's `model`: the client's model, or a Gemini client's URL model.
fn requested_model(doc: &Document) -> codec::Result<String> {
    let mut chars = doc.chars(doc.required(doc.root(), "model")?)?;
    let mut model = String::new();
    while let Some(c) = chars.next_scalar()? {
        model.push(c);
    }
    Ok(model.trim().to_owned())
}

fn copy(lease: &ScratchLease) -> Result<Vec<u8>, ExecError> {
    let mut body = Vec::with_capacity(lease.len());
    while body.len() < lease.len() {
        let chunk = lease
            .chunk(body.len())
            .map_err(|e| encoding(codec::Error::Storage(e)))?;
        body.extend_from_slice(chunk);
    }
    Ok(body)
}

/// A failure before anything was sent: a storage failure maps by its inner error;
/// anything else is a gateway defect, since the request passed this destination's fence.
pub(crate) fn encoding(error: codec::Error) -> ExecError {
    match error {
        codec::Error::Storage(ck_stream::Error::StorageExhausted | ck_stream::Error::Io(_)) => {
            ExecError::local(503, FailureScope::Request, "stream.storage_exhausted")
        }
        codec::Error::Storage(ck_stream::Error::Gone) => ExecError::local(410, FailureScope::Request, "stream.gone"),
        error => ExecError::local(500, FailureScope::Request, format!("request encoding failed: {error}")),
    }
}
