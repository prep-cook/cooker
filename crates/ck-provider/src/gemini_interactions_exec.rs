//! The Gemini Interactions executor (`gemini-interactions` credentials) over the internal
//! stream (`docs/EXECUTION-CONTRACT.md`), and the Interactions upload steps it shares with
//! the Devin executor.
//!
//! New in cooker-next: the contract arm of what 546ca49d ran on its old arm
//! (`ck-exec/src/gemini.rs` `interactions`, `interactions_body`, `interactions_revision`,
//! `interactions_exchange`). The request goes through the Interactions request egress
//! (`codec::interactions`), then the steps the old body builder applied after its pair:
//! the pair registry's thinking-summary step, the upstream model, the thinking suffix, the
//! input-id repair and the payload rules.

use crate::codec::gemini::request::GeminiCapability;
use crate::codec::gemini::response::Ingress as GeminiIngress;
use crate::codec::interactions::request::{Egress, InteractionsCapability};
use crate::codec::interactions::response::Ingress as InteractionsIngress;
use crate::codec::{self, BodyMode, Capability, Operation, RequestView, ResponseIngress};
use crate::exec::ExecError;
use crate::format::Format;
use crate::gemini::{self, API_VERSION, GeminiExecutor, MAX_LINE};
use crate::gemini_exec::{Call, copy, encoding, refused, streaming};
use crate::proxy::{self, GoHeaders};
use crate::types::{Attempt, Counted, Execute, Request, Streams, Upstream};
use bytes::Bytes;
use ck_stream::Writer;

/// The provider this executor serves through the pipeline.
pub const PROVIDER: &str = "gemini-interactions";

/// `Api-Revision` when neither the credential nor the client names one
/// (`gemini.rs` `INTERACTIONS_REVISION`).
const REVISION: &str = "2026-05-20";

/// The `gemini-interactions` executor: the Gemini key's client, its generation sent to
/// `{base}/v1beta/interactions`, its token count to Gemini's `countTokens` as at 546ca49d.
pub struct GeminiInteractions<'a>(pub &'a GeminiExecutor);

/// The destination of an Interactions key: Interactions for generation, Gemini's count
/// schema for a count, which goes to `countTokens`.
pub struct GeminiInteractionsCapability;

impl Capability for GeminiInteractionsCapability {
    fn destination(&self) -> &'static str {
        InteractionsCapability.destination()
    }

    fn validate(&self, view: RequestView<'_>) -> codec::Result<()> {
        if view.operation == Operation::CountTokens {
            GeminiCapability.validate(view)
        } else {
            InteractionsCapability.validate(view)
        }
    }
}

/// The response decoder of the call the attempt made. Boxed: the producer task moves it
/// once, and the variants differ in size.
pub enum GeminiInteractionsIngress {
    Interactions(Box<InteractionsIngress>),
    Count(Box<GeminiIngress>),
}

impl ResponseIngress for GeminiInteractionsIngress {
    fn flush_deadline(&self) -> Option<std::time::Instant> {
        match self {
            Self::Interactions(ingress) => ingress.flush_deadline(),
            Self::Count(ingress) => ingress.flush_deadline(),
        }
    }

    fn flush(&mut self, owner: &mut Writer) -> codec::Result<()> {
        match self {
            Self::Interactions(ingress) => ingress.flush(owner),
            Self::Count(ingress) => ingress.flush(owner),
        }
    }

    fn advance(&mut self, owner: &mut Writer, bytes: &[u8]) -> codec::Result<()> {
        match self {
            Self::Interactions(ingress) => ingress.advance(owner, bytes),
            Self::Count(ingress) => ingress.advance(owner, bytes),
        }
    }

    fn finish(&mut self, owner: &mut Writer) -> codec::Result<()> {
        match self {
            Self::Interactions(ingress) => ingress.finish(owner),
            Self::Count(ingress) => ingress.finish(owner),
        }
    }

    fn fail(&mut self, owner: &mut Writer, status: u16, scope: &'static str) -> codec::Result<()> {
        match self {
            Self::Interactions(ingress) => ingress.fail(owner, status, scope),
            Self::Count(ingress) => ingress.fail(owner, status, scope),
        }
    }
}

impl Execute for GeminiInteractions<'_> {
    type Capability = GeminiInteractionsCapability;
    type Ingress = GeminiInteractionsIngress;

    fn capability(&self, _attempt: &Attempt<'_>) -> GeminiInteractionsCapability {
        GeminiInteractionsCapability
    }

    async fn execute(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
    ) -> Result<Upstream<GeminiInteractionsIngress>, ExecError> {
        let stream = streaming(request.validated().view().document).map_err(encoding)?;
        let call = Call::new(attempt, request, "", |model| model.to_owned())?.speaking(Format::Interactions.as_str());
        let (body, tools) = upload(&call, request, streams.request, stream)?;
        let mode = if stream {
            BodyMode::Streaming
        } else {
            BodyMode::Buffered
        };
        let ingress = InteractionsIngress::new(
            streams.response,
            attempt.identity,
            Operation::Generate,
            mode,
            MAX_LINE as u64,
        )
        .map_err(encoding)?
        .with_tools(streams.response, tools)
        .map_err(encoding)?;
        let upstream = self.send(&call, body).await?;
        Ok(Upstream {
            status: upstream.status,
            headers: upstream.headers,
            body: upstream.body,
            ingress: GeminiInteractionsIngress::Interactions(Box::new(ingress)),
        })
    }

    async fn count_tokens(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
    ) -> Result<Counted<GeminiInteractionsIngress>, ExecError> {
        Ok(
            match self
                .0
                .count(attempt, request, streams, InteractionsCapability.destination())
                .await?
            {
                Counted::Upstream(up) => Counted::Upstream(Upstream {
                    status: up.status,
                    headers: up.headers,
                    body: up.body,
                    ingress: GeminiInteractionsIngress::Count(Box::new(up.ingress)),
                }),
            },
        )
    }

    /// Interactions has no compact; the capability refuses it at the fence.
    async fn compact(
        &self,
        _attempt: &Attempt<'_>,
        _request: &mut Request<'_>,
        _streams: Streams<'_>,
    ) -> Result<Upstream<GeminiInteractionsIngress>, ExecError> {
        Err(encoding(codec::Error::Unsupported))
    }
}

impl GeminiInteractions<'_> {
    /// Posts `body` to `{base}/v1beta/interactions` with the key, the custom headers and the
    /// API revision (`applyGeminiInteractionsRequestHeaders`, then the revision header); a
    /// non-2xx answer is the attempt's failure with the upstream's status and body.
    async fn send(&self, call: &Call<'_>, body: Vec<u8>) -> Result<proxy::Upstream, ExecError> {
        let credential = call.attempt().credential;
        let url = format!("{}/{API_VERSION}/interactions", gemini::base_url(credential));
        let mut headers = GoHeaders::new();
        headers.set("Content-Type", "application/json");
        let key = gemini::api_key(credential);
        if !key.is_empty() {
            headers.set("x-goog-api-key", key);
        }
        let client = &call.request().client;
        let session = crate::session::cpa_session_id(client.session);
        for (name, value) in crate::headers::custom_headers(&credential.attributes, client.headers, session.as_deref())
        {
            headers.set(&name, value);
        }
        headers.set("User-Agent", "cooker");
        revision(&mut headers, client.headers);
        crate::xai_url::new_request(&url)?;
        if let Some(error) = crate::xai_url::transport_refusal(&url) {
            return Err(error);
        }
        let http = self.0.client(credential, call.attempt().cfg);
        let upstream = proxy::send(&http, &url, headers, Bytes::from(body), None).await?;
        if (200..300).contains(&upstream.status) {
            return Ok(upstream);
        }
        Err(refused(upstream).await)
    }
}

/// The Interactions upload of a generation (546ca49d `interactions_body` after its pair): the
/// request egress, the pair registry's summary step, the model suffix's thinking (the Gemini
/// applier family), the input-id repair, then the payload rules. The egress writes `stream`
/// already, so the old arm's `stream` step has nothing to change.
fn upload(
    call: &Call<'_>,
    request: &Request<'_>,
    owner: &mut Writer,
    stream: bool,
) -> Result<(Vec<u8>, crate::codec::interactions::tools::Identities), ExecError> {
    let egress = Egress {
        model: &call.base_model,
        upstream_stream: stream,
    };
    let (encoded, tools) = egress
        .encode_with_tools(&request.validated(), owner)
        .map_err(encoding)?;
    let encoded = copy(&encoded)?;
    let encoded = summarized(encoded, request.client.original, call.source, &call.base_model);
    let baseline = call.baseline("", &encoded);
    let mut body = call.thinking("gemini", encoded)?;
    body = crate::gemini_payload::sanitize_interactions_input_ids(body);
    Ok((call.rules("", baseline.as_deref().unwrap_or_default(), body), tools))
}

/// `applyGeminiInteractionsRevisionHeader`: the credential's `Api-Revision`, else the
/// client's, else [`REVISION`].
fn revision(headers: &mut GoHeaders, client: &http::HeaderMap) {
    if headers.get("Api-Revision").is_none_or(str::is_empty)
        && let Some(value) = client
            .get("Api-Revision")
            .and_then(|v| v.to_str().ok())
            .filter(|v| !v.is_empty())
    {
        headers.set("Api-Revision", value);
    }
    if headers.get("Api-Revision").is_none_or(str::is_empty) {
        headers.set("Api-Revision", REVISION);
    }
}

/// The pair registry's summary step around the Interactions pair (`translate_registered`): the
/// summary intent of the client's original body, applied to the encoded upload for `model`.
/// `client` is the client protocol as `Format` names it.
pub fn summarized(upload: Vec<u8>, original: &[u8], client: &str, model: &str) -> Vec<u8> {
    let summary = crate::thinking::extract_translated_summary_config(original, client, Format::Interactions.as_str());
    crate::thinking::apply_summary_config_for_model(&upload, Format::Interactions.as_str(), model, summary)
}
