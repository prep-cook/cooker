//! The xAI executor over the internal stream.
//!
//! Ordinary generation streams upstream: `/responses` with `stream: true` under the chat base
//! URL, through the Responses request egress; the upstream body passes xAI's line rules
//! (`xai_events`) into the Responses response ingress. A native compact goes buffered to
//! `/responses/compact` on the official API. The executor shapes its encoded upload, never the client body
//! (`xai_shape`), with the payload rules last. HTTP Responses compaction triggers use the native
//! compact endpoint and return through the Responses generation egress.

use crate::codec::document::{Document, Value};
use crate::codec::event::Identity;
use crate::codec::images::response::sent_tool;
use crate::codec::responses::request::{Egress, validate_xai};
use crate::codec::responses::response::Ingress;
use crate::codec::{self, BodyMode, Capability, Operation, RequestView};
use crate::exec::{ExecError, copy, encoding, requested_model, source};
use crate::format::Format;
use crate::json::{self as gj, Kind};
use crate::thinking::parse_suffix;
use bytes::Bytes;
use ck_config::Config;
use sha2::{Digest, Sha256};

use crate::native_responses::{self, Alternate, Target, Wire};
use crate::reasoning_recover;

use crate::openai_compat_http::{self as wire, GoHeaders};
use crate::types::{Attempt, Counted, Execute, Request, Streams, Upstream};
use crate::xai::{self, MAX_LINE, XaiExecutor};
use crate::xai_events::{Compaction, Events, XaiIngress};
use crate::xai_request::Prepared;
use crate::xai_response::{self as response, text};
use crate::xai_shape::{self as shape, Inbound};

pub(crate) mod count;

/// The capability key of xAI credentials.
pub const DESTINATION: &str = "xai";

/// Whether a Responses body asks for a native compact instead of generation.
pub fn is_compaction_trigger(body: &[u8]) -> bool {
    crate::responses_compaction::has_trigger(body)
}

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
            Operation::Generate | Operation::Compact | Operation::CountTokens => validate_xai(view),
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
fn generation_ingress(response: &mut ck_stream::Writer, identity: Identity, body: &[u8]) -> Result<Ingress, ExecError> {
    let mut ingress = Ingress::generation(
        response,
        identity,
        BodyMode::Streaming,
        MAX_LINE as u64,
        sent_tool(body),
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
        let call = Call::new(attempt, request)?;
        if call.source == Format::OpenAIResponse && is_compaction_trigger(request.client.original) {
            return self.compact_request(&call, streams, true).await;
        }
        let (upload, mark) = encode_generation(request, streams.request, attempt.model)?;
        let mut prepared = call.shape(&upload, Some(&self.replay), true)?;
        call.report(&prepared.body);
        let headers = call.headers(&prepared.session_id, true, true);
        let shaped = std::mem::take(&mut prepared.body);
        let input_hash = mark.map(|_| Sha256::digest(gj::get(&shaped, "input").raw()));
        let shaped_key = mark.map(|_| native_responses::native_key(Sha256::new(), &prepared.base_model, &shaped));
        let mut body = call.rules(Format::Codex, &upload, shaped)?;
        let url = xai::endpoint(&xai::chat_base_url(attempt.credential), "/responses");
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
        let mut ingress = generation_ingress(streams.response, attempt.identity, &body)?;
        let stream = request
            .client
            .streaming
            .unwrap_or_else(|| gj::get(request.client.original, "stream").bool());
        // Buffered clients also need the terminal echo and reported usage.
        let headers = alternate_headers.filter(|_| wire.uses_alternate).unwrap_or(headers);
        let (upstream, recovered) = self
            .send_responses(&call, url, headers, body, &prepared.replay_scope)
            .await
            .inspect_err(|error| {
                wire.refused(request.native, error.status, &error.body);
            })?;
        // A stored response to the shorter upload cannot bind the original history.
        let wire = if recovered { wire.without_storage() } else { wire };
        wire.observe(request.native, &mut ingress, stream);
        let events = Events::new(ingress, prepared, self.replay.clone(), &upload);
        Ok(Upstream {
            status: upstream.status,
            headers: upstream.headers,
            body: upstream.body,
            ingress: XaiIngress::Generate(Box::new(events)),
        })
    }

    async fn count_tokens(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
    ) -> Result<Counted<XaiIngress>, ExecError> {
        let call = Call::new(attempt, request)?;
        let upload = encode(&request.validated(), true, streams.request, attempt.model)?;
        // Count only the supplied history, not reasoning replayed by the gateway.
        let prepared = call.shape(&upload, None, true)?;
        let shaped = call.rules(Format::Codex, &upload, prepared.body)?;
        let (body, overhead) = count::upload(&shaped);
        let url = xai::endpoint(&xai::compact_base_url(attempt.credential), "/tokenize-text");
        let upstream = self
            .send(&call, &url, call.headers("", false, false), body.into())
            .await?;
        Ok(Counted::Upstream(Upstream {
            status: upstream.status,
            headers: upstream.headers,
            body: upstream.body,
            ingress: XaiIngress::Count(Box::new(count::Ingress::new(attempt.identity, overhead))),
        }))
    }

    /// `executeCompactRequest` on the official API; a success clears the session's replay.
    async fn compact(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
    ) -> Result<Upstream<XaiIngress>, ExecError> {
        let call = Call::new(attempt, request)?;
        self.compact_request(&call, streams, false).await
    }
}

impl XaiExecutor {
    async fn compact_request(
        &self,
        call: &Call<'_>,
        streams: Streams<'_>,
        trigger: bool,
    ) -> Result<Upstream<XaiIngress>, ExecError> {
        let attempt = call.attempt;
        let upload = encode(&call.request.validated(), false, streams.request, attempt.model)?;
        let previous = text(&gj::get(&upload, "previous_response_id"));
        let mut prepared = call.shape(&upload, Some(&self.replay), false)?;
        let body = shape::compact_body(std::mem::take(&mut prepared.body), &previous);
        call.report(&body);
        let body = call.rules(Format::OpenAIResponse, &upload, body)?;
        let headers = call.headers(&prepared.session_id, false, false);
        let url = xai::endpoint(&xai::compact_base_url(attempt.credential), "/responses/compact");
        let ingress = if trigger {
            let client = &call.request.client;
            let streaming = client
                .streaming
                .unwrap_or_else(|| gj::get(client.original, "stream").bool());
            Ingress::compaction_trigger(streams.response, attempt.identity, MAX_LINE as u64, streaming)
        } else {
            Ingress::new(
                streams.response,
                attempt.identity,
                Operation::Compact,
                BodyMode::Buffered,
                MAX_LINE as u64,
            )
        }
        .map_err(encoding)?;
        let scope = prepared.replay_scope;
        let (upstream, _) = self.send_responses(call, url, headers, body, &scope).await?;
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

    async fn send_responses(
        &self,
        call: &Call<'_>,
        url: String,
        headers: GoHeaders,
        body: Vec<u8>,
        scope: &crate::xai_replay::ReplayScope,
    ) -> Result<(wire::Upstream, bool), ExecError> {
        let body = Bytes::from(body);
        match self.send(call, &url, headers.clone(), body.clone()).await {
            Err(error) if reasoning_recover::xai_refusal(error.status, &error.body) => {
                let Some(retry) = reasoning_recover::resend(&body, call.request) else {
                    return Err(error);
                };
                crate::xai_replay::clear(&self.replay, scope);
                self.send(call, &url, headers, retry.into())
                    .await
                    .map(|upstream| (upstream, true))
            }
            result => result.map(|upstream| (upstream, false)),
        }
    }

    /// Posts `body` to `url` through the credential's client; a non-2xx answer is the
    /// attempt's failure with `xaiStatusErr`'s status and retry hint and the upstream's body
    /// and headers as received. The request, the answer's metadata and every body chunk go
    /// to the capture, and the round trip and first byte to the usage tracker.
    async fn send(
        &self,
        call: &Call<'_>,
        url: &str,
        headers: GoHeaders,
        body: Bytes,
    ) -> Result<wire::Upstream, ExecError> {
        // Refused before anything is sent, so the token never reaches a host the url crate
        // reads differently from Go.
        crate::endpoint_url::new_request(url)?;
        if let Some(error) = crate::endpoint_url::transport_refusal(url) {
            return Err(error);
        }
        let client = self.clients.for_credential(call.attempt.credential, call.cfg);
        let usage = call.request.client.usage;
        let (credential, pairs) = (call.attempt.credential, headers.pairs());
        let capture = wire::Capture::on(
            usage.capture().clone(),
            credential,
            xai::PROVIDER,
            url,
            "POST",
            pairs,
            &body,
        );
        usage.round_trip_started();
        let upstream = wire::send(&client, url, headers, body).await;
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
        crate::upstream::attach_headers(&mut error, headers);
        Err(error)
    }
}

/// One attempt's facts the upload shaping and the send read; also the WebSocket turn's
/// (`xai_ws`).
pub(crate) struct Call<'r> {
    pub(crate) attempt: &'r Attempt<'r>,
    request: &'r Request<'r>,
    /// The attempt's config, as Go binds it for the credential (`cfg.ForAPIKey()`).
    pub(crate) cfg: &'r Config,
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

    /// The upload shaped for xAI.
    pub(crate) fn shape(
        &self,
        upload: &[u8],
        store: Option<&crate::xai_replay::Store>,
        stream: bool,
    ) -> Result<Prepared, ExecError> {
        let client = &self.request.client;
        let inbound = Inbound {
            source: self.source,
            model: self.attempt.model,
            payload: upload,
            headers: client.headers,
            resolved: self.attempt.resolved_model,
            execution_session: client.execution_session,
            derived_session: client.derived_session,
            principal: &client.caller.principal,
            credential: &self.attempt.credential.id,
        };
        shape::shape(&inbound, self.cfg, store, stream, required_members(upload))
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
            || crate::payload::Rules::of(self.cfg).has_rules()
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
    /// for the reasoning effort, and the model xAI should serve.
    pub(crate) fn report(&self, body: &[u8]) {
        let usage = self.request.client.usage;
        usage.request_for(xai::PROVIDER, body);
        usage.upstream_model(&parse_suffix(self.attempt.model).model_name);
    }

    /// The configured payload rules, the last change to the body (Go `finalizePayload`).
    pub(crate) fn rules(&self, protocol: Format, original: &[u8], body: Vec<u8>) -> Result<Vec<u8>, ExecError> {
        let rules = crate::payload::Rules::of(self.cfg);
        let body = crate::payload::apply(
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
        )?;
        Ok(crate::thinking::normalize_after_payload_rules(
            &rules,
            body,
            self.attempt.model,
            "xai",
            xai::PROVIDER,
            || {
                self.attempt
                    .resolved_model
                    .map(|r| crate::thinking::ModelCaps::from(&r.info))
            },
        ))
    }

    /// `applyXAIChatHeaders` for generation, `applyXAIHeaders` for a compact.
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
    let shaped = call.shape(&delta, None, true).ok()?.body;
    if native_responses::native_key(Sha256::new(), model, &shaped) != shaped_key {
        return None;
    }
    let input = gj::get(&shaped, "input");
    (input.is_array() && !input.array().is_empty()).then(|| input.raw().to_vec())
}

fn encode_generation(
    request: &Request<'_>,
    owner: &mut ck_stream::Writer,
    model: &str,
) -> Result<(Vec<u8>, Option<usize>), ExecError> {
    let validated = request.validated();
    let Some(start) = native_responses::input_start(request) else {
        return encode(&validated, true, owner, model).map(|body| (body, None));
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
    model: &str,
) -> Result<Vec<u8>, ExecError> {
    let egress = Egress {
        destination: DESTINATION,
        upstream_stream: stream,
    };
    copy(&egress.encode_for_model(request, owner, model).map_err(encoding)?)
}
