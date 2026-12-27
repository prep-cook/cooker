//! The Devin executor over the internal stream.
//!
//! The request goes through the Interactions request egress
//! (`codec::interactions`) and the pair registry's thinking-summary step, which is what the old
//! arm's `translate_request` to Interactions did. The Devin steps then run on that Interactions
//! body as they do for an Interactions client (after request conversion): the chat-model
//! parse, the user-turn check, the protobuf build, the sensitive-word matcher, the payload
//! rules on the protobuf's JSON view, the Connect headers and the request log. The Connect frames come back as
//! Interactions events (a stream) or one Interactions response (buffered), which the
//! Interactions response ingress decodes into the canonical stream.
//!
//! Devin has no token-counting endpoint (the old arm answered a length estimate, the local count
//! the owner removed): a count is refused. Interactions has no compact.

use std::sync::Arc;

use crate::codec::interactions::request::{Egress, InteractionsCapability};
use crate::codec::interactions::response::Ingress;
use crate::codec::{self, BodyMode, Capability, Operation, RequestView, document::Value};
use crate::codex_exec::{copy, encoding, source, streaming};
use crate::devin::DevinExecutor;
use crate::exec::{
    ExecError, ExecRequest, Operation as ExecOperation, ResponseBody, UpstreamStage, UsageObserver, UsageSink,
};
use crate::format::Format;
use crate::gemini::MAX_LINE;
use crate::gemini_interactions_exec::summarized;
use crate::types::{Attempt, Body, Counted, Execute, Request, Streams, Upstream};
use bytes::Bytes;
use futures_util::StreamExt;

/// The Interactions destination less what Devin's own request cannot say: it has no member for
/// a forced tool choice or for structured output, so a request that asks for either is refused.
pub struct DevinCapability;

impl Capability for DevinCapability {
    fn destination(&self) -> &'static str {
        InteractionsCapability.destination()
    }

    fn validate(&self, view: RequestView<'_>) -> codec::Result<()> {
        InteractionsCapability.validate(view)?;
        let doc = view.document;
        let root = doc.root();
        if let Some(choice) = doc.member(root, "tool_choice")? {
            let free = match doc.node(choice)?.value {
                Value::Null => true,
                Value::Object => false,
                // With no tool declared, calling none is what happens anyway.
                _ if doc.string_is(choice, "none")? => match doc.member(root, "tools")? {
                    Some(tools) => doc.node(tools)?.first.is_none(),
                    None => true,
                },
                _ => doc.string_is(choice, "auto")?,
            };
            if !free {
                return Err(codec::Error::Unsupported);
            }
        }
        if let Some(format) = doc.member(root, "response_format")?
            && !matches!(doc.node(format)?.value, Value::Null)
        {
            // A Gemini client states the kind of answer as a MIME type beside `type`.
            let text = match doc.member(format, "responseMimeType")? {
                Some(_) => crate::boundary::is(doc, format, "responseMimeType", "text/plain")?,
                None => crate::boundary::is(doc, format, "type", "text")?,
            };
            if !text {
                return Err(codec::Error::Unsupported);
            }
        }
        Ok(())
    }
}

impl Execute for DevinExecutor {
    type Capability = DevinCapability;
    type Ingress = Ingress;

    fn capability(&self, _attempt: &Attempt<'_>) -> DevinCapability {
        DevinCapability
    }

    async fn execute(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
    ) -> Result<Upstream<Ingress>, ExecError> {
        let doc = request.validated().view().document;
        let client = &request.client;
        // A Gemini client names its stream choice in its route.
        let stream = match client.streaming {
            Some(stream) => stream,
            None => streaming(doc).map_err(encoding)?,
        };
        let protocol = source(doc).map_err(encoding)?;
        let requested_model = crate::gemini_exec::requested_model(doc).map_err(encoding)?;
        // The old arm's `translate_request(client, Interactions)`: the pair with `ctx.model` the
        // attempt's model, then the summary step on the client's original body.
        let egress = Egress {
            model: attempt.model,
            upstream_stream: stream,
        };
        let (encoded, tools) = egress
            .encode_with_tools(&request.validated(), streams.request)
            .map_err(encoding)?;
        let encoded = copy(&encoded)?;
        let body = Bytes::from(summarized(encoded, client.original, protocol.as_str(), attempt.model));
        let original = if client.original.is_empty() {
            body.clone()
        } else {
            Bytes::copy_from_slice(client.original)
        };
        let exec = ExecRequest {
            operation: ExecOperation::Generate,
            source_format: protocol,
            response_format: Format::Interactions,
            requested_model,
            model: attempt.model.to_owned(),
            original_body: original,
            body,
            stream,
            alt: client.alt.map(str::to_owned),
            session: client.session.map(str::to_owned),
            execution_session: client.execution_session.map(str::to_owned),
            derived_session: client.derived_session.map(str::to_owned),
            request_path: client.route.to_owned(),
            headers: client.headers.clone(),
            caller: client.caller.clone(),
            resolved_model: attempt.resolved_model.cloned(),
            usage: UsageSink::new(Arc::new(RequestSide(client.usage.clone())))
                .with_capture(client.usage.capture().clone()),
        };
        let answer = self.execute_interactions(attempt.credential, exec, attempt.cfg).await?;
        let (mode, body): (BodyMode, Body) = match answer.body {
            ResponseBody::Stream(body) => (BodyMode::Streaming, body),
            ResponseBody::Buffered(body) => (
                BodyMode::Buffered,
                futures_util::stream::once(async { Ok(body) }).boxed(),
            ),
        };
        let ingress = Ingress::new(
            streams.response,
            attempt.identity,
            Operation::Generate,
            mode,
            MAX_LINE as u64,
        )
        .map_err(encoding)?
        .with_tools(streams.response, tools)
        .map_err(encoding)?;
        Ok(Upstream {
            status: answer.status,
            headers: answer.headers,
            body,
            ingress,
        })
    }

    /// Devin has no token-counting endpoint.
    async fn count_tokens(
        &self,
        _attempt: &Attempt<'_>,
        _request: &mut Request<'_>,
        _streams: Streams<'_>,
    ) -> Result<Counted<Ingress>, ExecError> {
        Err(crate::pipeline::local_count_refused())
    }

    /// Interactions has no compact; the capability refuses it at the fence.
    async fn compact(
        &self,
        _attempt: &Attempt<'_>,
        _request: &mut Request<'_>,
        _streams: Streams<'_>,
    ) -> Result<Upstream<Ingress>, ExecError> {
        Err(encoding(codec::Error::Unsupported))
    }
}

/// The request-side half of the attempt's usage sink, plus the served model:
/// the Devin steps also report the upstream's response usage, which the canonical stream
/// carries instead, so it stops here. Go's Devin reporter takes the response model only from the
/// upstream's usage frames, which the canonical stream does not carry (its model is the one the
/// client asked for), so that one passes through.
struct RequestSide(UsageSink);

impl UsageObserver for RequestSide {
    fn response_body(&self, _: Format, _: &[u8]) {}
    fn response_line(&self, _: Format, _: &[u8]) {}
    fn request(&self, format: Format, payload: &[u8]) {
        self.0.request(format, payload);
    }
    fn upstream_model(&self, model: &str) {
        self.0.upstream_model(model);
    }
    fn response_model(&self, model: &str) {
        self.0.response_model(model);
    }
    fn round_trip_started(&self) {
        self.0.round_trip_started();
    }
    fn first_byte(&self) {
        self.0.first_byte();
    }
    fn upstream_stage(&self, stage: UpstreamStage) {
        self.0.upstream_stage(stage);
    }
}
