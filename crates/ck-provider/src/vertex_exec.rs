//! The Vertex AI executor over the internal stream.
//!
//! Google models go through the Gemini request egress to the publisher model's
//! `generateContent`, or `streamGenerateContent?alt=sse` when the upstream streams, and a token
//! count to its `countTokens`. The upload is adjusted as the Gemini API executor adjusts its
//! own ([`Call`]): the model suffix's thinking, the body `model` when the upload names one,
//! and the payload rules last. Function call and response ids are not sent: Vertex refuses
//! them, and its calls and responses pair by order and name. Partner and open models, and credentials that opt in, take the
//! OpenAI-compatible `endpoints/openapi` route through the relay executor's Chat generation and
//! local count. Neither route has a native compact.
//!
//! Imagen models generate at `predict`, as the old route sent them: a service account's
//! buffered generation in Imagen's own request format (the prompt and options read from the
//! Gemini upload), any other Imagen generation (an API key, or a streamed one) the Gemini
//! upload. `predict` answers one JSON body. For a Gemini client, keep its native
//! predictions except on the service account's buffered generation.

use crate::codec::chat::response::Ingress as ChatIngress;
use crate::codec::client_tools::ClientTools;
use crate::codec::document::{Document, Value};
use crate::codec::gemini::request::{Egress, GeminiCapability};
use crate::codec::gemini::response::{Imagen, Ingress as GeminiIngress};
use crate::codec::{self, BodyMode, Capability, Operation, RequestEgress, RequestView, ResponseIngress};
use crate::credential::Credential;
use crate::exec::ExecError;
use crate::format::Format;
use crate::json as gj;
use crate::thinking::parse_suffix;
use bytes::Bytes;
use ck_stream::Writer;

use crate::gemini::MAX_LINE;
use crate::gemini_exec::{COUNT_WRAPPER, Call, copy, encoding, refused, streaming};
use crate::google_wire::{self as wire, Method};
use crate::openai_compat_exec::{self as relay, CHAT_PATH, RelayCapability, Route};
use crate::proxy::{self, GoHeaders};
use crate::types::{Attempt, Counted, Execute, Request, Streams, Upstream};
use crate::upstream::{record_answer, record_failure, record_send};
use crate::vertex::{self, Auth, VertexExecutor};
use crate::vertex_openapi;

/// Members of Vertex's `CountTokensRequest` that a Gemini generation request can carry.
const COUNT_MEMBERS: [&str; 5] = ["model", "contents", "systemInstruction", "tools", "generationConfig"];

/// The route an attempt's model takes: the Gemini request codec, or the relay's Chat codec
/// without its native compact. `google_key` marks an API key bound for Google's Vertex host.
pub enum VertexCapability {
    Gemini { google_key: bool },
    OpenApi,
}

impl Capability for VertexCapability {
    fn destination(&self) -> &'static str {
        match self {
            Self::Gemini { .. } => GeminiCapability.destination(),
            Self::OpenApi => RelayCapability.destination(),
        }
    }

    fn validate(&self, view: RequestView<'_>) -> codec::Result<()> {
        match self {
            // Vertex accepts an API key only for generation, and its count request has no
            // cached content, which changes the count.
            Self::Gemini { google_key }
                if view.operation == Operation::CountTokens && (*google_key || cached_content(view.document)?) =>
            {
                Err(codec::Error::Unsupported)
            }
            Self::Gemini { .. } => GeminiCapability.validate(view),
            Self::OpenApi if view.operation == Operation::Compact => Err(codec::Error::Unsupported),
            Self::OpenApi => RelayCapability.validate(view),
        }
    }
}

/// The response decoder of the route the attempt took. Boxed: the producer task moves it
/// once, and the variants differ in size.
pub enum VertexIngress {
    Gemini(Box<GeminiIngress>),
    Chat(Box<ChatIngress>),
}

impl ResponseIngress for VertexIngress {
    fn flush_deadline(&self) -> Option<std::time::Instant> {
        match self {
            Self::Gemini(ingress) => ingress.flush_deadline(),
            Self::Chat(ingress) => ingress.flush_deadline(),
        }
    }

    fn flush(&mut self, owner: &mut Writer) -> codec::Result<()> {
        match self {
            Self::Gemini(ingress) => ingress.flush(owner),
            Self::Chat(ingress) => ingress.flush(owner),
        }
    }

    fn advance(&mut self, owner: &mut Writer, bytes: &[u8]) -> codec::Result<()> {
        match self {
            Self::Gemini(ingress) => ingress.advance(owner, bytes),
            Self::Chat(ingress) => ingress.advance(owner, bytes),
        }
    }

    fn finish(&mut self, owner: &mut Writer) -> codec::Result<()> {
        match self {
            Self::Gemini(ingress) => ingress.finish(owner),
            Self::Chat(ingress) => ingress.finish(owner),
        }
    }

    fn fail(&mut self, owner: &mut Writer, status: u16, scope: &'static str) -> codec::Result<()> {
        match self {
            Self::Gemini(ingress) => ingress.fail(owner, status, scope),
            Self::Chat(ingress) => ingress.fail(owner, status, scope),
        }
    }
}

impl Execute for VertexExecutor {
    type Capability = VertexCapability;
    type Ingress = VertexIngress;

    fn capability(&self, attempt: &Attempt<'_>) -> VertexCapability {
        if vertex_openapi::should_execute(attempt.credential, attempt.model) {
            VertexCapability::OpenApi
        } else {
            VertexCapability::Gemini {
                google_key: google_api_key(attempt.credential),
            }
        }
    }

    async fn execute(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
    ) -> Result<Upstream<VertexIngress>, ExecError> {
        match self.capability(attempt) {
            VertexCapability::Gemini { .. } => self.google(attempt, request, streams, Operation::Generate).await,
            VertexCapability::OpenApi => self.endpoints_openapi(attempt, request, streams).await,
        }
    }

    async fn count_tokens(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
    ) -> Result<Counted<VertexIngress>, ExecError> {
        match self.capability(attempt) {
            VertexCapability::Gemini { .. } => self
                .google(attempt, request, streams, Operation::CountTokens)
                .await
                .map(Counted::Upstream),
            VertexCapability::OpenApi => Err(crate::pipeline::local_count_refused()),
        }
    }

    /// Vertex has no native compact; [`VertexCapability`] refuses it at the fence.
    async fn compact(
        &self,
        _attempt: &Attempt<'_>,
        _request: &mut Request<'_>,
        _streams: Streams<'_>,
    ) -> Result<Upstream<VertexIngress>, ExecError> {
        Err(encoding(codec::Error::Unsupported))
    }
}

impl VertexExecutor {
    /// A Google model's generation or token count through the Gemini request codec.
    async fn google(
        &self,
        attempt: &Attempt<'_>,
        request: &Request<'_>,
        streams: Streams<'_>,
        operation: Operation,
    ) -> Result<Upstream<VertexIngress>, ExecError> {
        let count = operation == Operation::CountTokens;
        let doc = request.validated().view().document;
        let target = Target::new(attempt)?;
        let imagen = !count && vertex::is_imagen(parse_suffix(attempt.model).model_name.trim());
        // Ordinary native Gemini generation streams upstream even for a
        // buffered client. Imagen alone uses the original HTTP action here.
        let client_stream = !count
            && match (imagen, request.client.streaming) {
                (true, Some(stream)) => stream,
                _ => streaming(doc).map_err(encoding)?,
            };
        // Vertex streams one candidate only; a request for several calls `generateContent`. An
        // Imagen model streams as the client asked, at `predict`.
        let stream = client_stream && (imagen || !several_candidates(doc).map_err(encoding)?);
        // Only a service account's buffered generation speaks Imagen's own format.
        let imagen_wire = imagen && !stream && matches!(target.auth, Auth::ServiceAccount { .. });
        let call = Call::new(attempt, request, vertex::PROVIDER, |model| target.resource(model))?;
        let egress = Egress {
            destination: GeminiCapability.destination(),
            upstream_stream: stream,
        };
        let upload = copy(&egress.encode(&request.validated(), streams.request).map_err(encoding)?)?;
        let (body, method) = match (count, stream) {
            (true, _) => (count_body(&call, upload)?, Method::CountTokens),
            // Imagen's own body, read from the Gemini upload as the old route read its
            // translated body; the defaults check that body before the rules run.
            (false, false) if imagen_wire => {
                let body = vertex::imagen_request(&upload)?;
                let baseline = call.baseline("", &body);
                (
                    call.rules("", baseline.as_deref().unwrap_or_default(), body)?,
                    Method::Predict,
                )
            }
            (false, _) if imagen => (call.generate(vertex::strip_call_ids(upload))?, Method::Predict),
            (false, true) => (call.generate(vertex::strip_call_ids(upload))?, Method::StreamGenerate),
            (false, false) => (call.generate(vertex::strip_call_ids(upload))?, Method::Generate),
        };
        // `predict` answers one JSON body, also to a streamed request.
        let mode = if stream && !imagen {
            BodyMode::Streaming
        } else {
            BodyMode::Buffered
        };
        let ingress = GeminiIngress::new(streams.response, attempt.identity, operation, mode, MAX_LINE as u64)
            .map_err(encoding)?
            .with_tools(ClientTools::of(doc).map_err(encoding)?);
        let native_imagen = imagen
            && crate::boundary::is(
                doc,
                doc.required(doc.root(), "x_ck").map_err(encoding)?,
                "original_protocol",
                "gemini",
            )
            .map_err(encoding)?;
        let ingress = ingress.for_native_imagen(native_imagen.then(|| {
            if imagen_wire {
                Imagen::ServiceAccount(call.base_model.clone())
            } else {
                Imagen::Predictions
            }
        }));
        let mut upstream = self.send(attempt, request, &target, &call, method, body).await?;
        if imagen && !native_imagen {
            upstream.body = imagen_answer(upstream.body, &call.base_model).await?;
        }
        Ok(Upstream {
            status: upstream.status,
            headers: upstream.headers,
            body: upstream.body,
            ingress: VertexIngress::Gemini(Box::new(ingress)),
        })
    }

    /// Posts `body` to the model's `method` with the credential (an API key, or a fresh access
    /// token) and the custom headers, recording the call's request-side facts; a
    /// non-2xx answer is the attempt's failure with the upstream's status and body as received.
    async fn send(
        &self,
        attempt: &Attempt<'_>,
        request: &Request<'_>,
        target: &Target,
        call: &Call<'_>,
        method: Method,
        body: Vec<u8>,
    ) -> Result<proxy::Upstream, ExecError> {
        let credential = attempt.credential;
        let url = &wire::model_url(&target.models, &call.base_model, method);
        // Refused before the token exchange and before anything is sent, so no credential
        // reaches a host the url crate reads differently from Go.
        vertex::check_url(url)?;
        if let Some(error) = crate::xai_url::transport_refusal(url) {
            return Err(error);
        }
        let client = self.client(credential, attempt.cfg);
        let mut headers = GoHeaders::new();
        headers.set("Content-Type", "application/json");
        match &target.auth {
            Auth::ApiKey { key, .. } => wire::api_key(&mut headers, key),
            Auth::ServiceAccount { account, .. } => {
                let token = self.mint(&client, account).await?;
                // An empty token sends no Authorization, as Go's token source does.
                if !token.is_empty() {
                    headers.set("Authorization", format!("Bearer {token}"));
                }
            }
        }
        let client_side = &request.client;
        let session = crate::session::cpa_session_id(client_side.session);
        for (name, value) in
            crate::headers::custom_headers(&credential.attributes, client_side.headers, session.as_deref())
        {
            headers.set(&name, value);
        }
        if matches!(target.auth, Auth::ApiKey { .. }) {
            headers.set("User-Agent", "cooker");
        }
        // A count is not generation usage.
        let (usage, generation) = (client_side.usage, method != Method::CountTokens);
        if generation {
            if usage.enabled() {
                usage.request(Format::Gemini, &body);
            }
            usage.upstream_model(&call.base_model);
        }
        let body = Bytes::from(body);
        let sent = (headers.pairs(), &body);
        record_send(usage, generation, credential, vertex::PROVIDER, url, sent);
        let upstream = proxy::send(&client, url, headers, body, None)
            .await
            .inspect_err(|error| record_failure(usage, error))?;
        let upstream = proxy::Upstream {
            body: record_answer(usage, generation, upstream.status, &upstream.headers, upstream.body),
            ..upstream
        };
        if (200..300).contains(&upstream.status) {
            return Ok(upstream);
        }
        Err(refused(upstream).await)
    }

    /// A partner or open model's Chat generation at the credential's `endpoints/openapi` base,
    /// as the relay executor sends it, without a compatibility config.
    async fn endpoints_openapi(
        &self,
        attempt: &Attempt<'_>,
        request: &Request<'_>,
        streams: Streams<'_>,
    ) -> Result<Upstream<VertexIngress>, ExecError> {
        let model = openapi_model(attempt.model);
        let route = async {
            let (base_url, key) = vertex::openapi_route(attempt.credential)?;
            // Refused before the token exchange, as the relay refuses it before its send.
            let url = crate::openai_compat::endpoint(&base_url, CHAT_PATH);
            crate::xai_url::new_request(&url)?;
            if let Some(error) = crate::xai_url::transport_refusal(&url) {
                return Err(error);
            }
            let client = self.client(attempt.credential, attempt.cfg);
            let api_auth = matches!(key, vertex::OpenApiKey::Key(_));
            let key = self.openapi_key(&client, key).await?;
            Ok(Route {
                client,
                base_url,
                key,
                api_auth,
                compat: None,
            })
        }
        .await;
        // The usage record names the executor whose token rule applies, with the normalized
        // model: Vertex when the route or its credential fails, the relay for everything after
        // (as `VertexExecutor::openapi`).
        let executor = if route.is_ok() {
            "OpenAICompatExecutor"
        } else {
            "GeminiVertexExecutor"
        };
        request
            .client
            .usage
            .delegated_executor(executor, &parse_suffix(&model).model_name);
        let route = route?;
        let upstream = relay::chat(&with_model(attempt, &model), request, streams, route).await?;
        Ok(Upstream {
            status: upstream.status,
            headers: upstream.headers,
            body: upstream.body,
            ingress: VertexIngress::Chat(Box::new(upstream.ingress)),
        })
    }
}

/// An Imagen `predict` answer as one Gemini response (`convertImagenToGeminiResponse`), which the
/// Gemini ingress then reads; an answer without `predictions` passes as it is. A body over the
/// ingress limit passes unconverted, for the ingress to refuse as it refuses any oversized body.
async fn imagen_answer(body: crate::types::Body, model: &str) -> Result<crate::types::Body, ExecError> {
    use futures_util::StreamExt;
    let data = proxy::read_all(body, MAX_LINE + 1, false).await?;
    let data = if data.len() > MAX_LINE {
        data
    } else {
        Bytes::from(vertex::imagen_response(&data, model))
    };
    Ok(futures_util::stream::once(async move { Ok(data) }).boxed())
}

/// Where a Google model's requests go and how they authenticate.
struct Target {
    auth: Auth,
    /// The publisher's model collection URL.
    models: String,
}

impl Target {
    fn new(attempt: &Attempt<'_>) -> Result<Self, ExecError> {
        let auth = vertex::auth_for(attempt.credential)?;
        let models = vertex::models_url(&auth);
        Ok(Self { auth, models })
    }

    /// The model's resource name, as Vertex request bodies name it: under the service
    /// account's project and location, or under the publisher an API key's URL names.
    fn resource(&self, model: &str) -> String {
        match &self.auth {
            Auth::ServiceAccount { project, location, .. } => {
                format!("projects/{project}/locations/{location}/publishers/google/models/{model}")
            }
            Auth::ApiKey { .. } => {
                let at = self.models.find("/publishers/").map_or(0, |at| at + 1);
                format!("{}/{model}", &self.models[at..])
            }
        }
    }
}

/// A `countTokens` body. Vertex's count request is flat: a Gemini client's
/// `generateContentRequest` unwraps into it. The generation members it has no field for and
/// that do not change the count (`safetySettings`, `toolConfig`, `labels`, and a null
/// `cachedContent`; the fence refuses any other), which Vertex refuses as unknown names, are
/// not sent, nor are function call and response ids. Then, as for generation, the upstream
/// model and the payload rules last.
fn count_body(call: &Call<'_>, upload: Vec<u8>) -> Result<Vec<u8>, ExecError> {
    let mut projected = Vec::with_capacity(upload.len());
    {
        let wrapped = gj::get(&upload, COUNT_WRAPPER);
        let request = if wrapped.exists() { wrapped.raw() } else { &upload[..] };
        projected.push(b'{');
        gj::parse(request).each(|key, value| {
            if COUNT_MEMBERS.iter().any(|m| key.bytes().as_ref() == m.as_bytes()) {
                if projected.len() > 1 {
                    projected.push(b',');
                }
                projected.extend_from_slice(key.raw());
                projected.push(b':');
                projected.extend_from_slice(value.raw());
            }
            true
        });
        projected.push(b'}');
    }
    drop(upload);
    let mut body = vertex::strip_call_ids(projected);
    // Default rules check the projection as it was before the rules' own rewrites (the Codex
    // tool normalization).
    let original = call.baseline("", &body);
    if gj::get(&body, "model").exists() {
        call.name_model(&mut body, "model");
    }
    call.rules("", original.as_deref().unwrap_or_default(), body)
}

/// Whether the request names cached content: a Gemini client's `cachedContent`, kept as its
/// native parameter. A null one is unset in protobuf JSON.
fn cached_content(doc: &Document) -> codec::Result<bool> {
    let mut node = doc.root();
    for name in ["x_ck", "provider_parameters", "gemini", "cachedContent"] {
        match doc.member(node, name)? {
            Some(member) => node = member,
            None => return Ok(false),
        }
    }
    Ok(!matches!(doc.node(node)?.value, Value::Null))
}

/// Whether the credential authenticates to Google's Vertex host with an API key, which
/// Vertex accepts only for `generateContent` and `streamGenerateContent`.
fn google_api_key(credential: &Credential) -> bool {
    let (key, base) = vertex::api_creds(credential);
    !key.is_empty() && vertex_openapi::is_google_host(&base)
}

/// Whether the request asks for more than one candidate (Chat `n`, Gemini `candidateCount`);
/// the Gemini fence admits only an unsigned `n`.
fn several_candidates(doc: &Document) -> codec::Result<bool> {
    match doc.member(doc.root(), "n")? {
        Some(n) => Ok(doc.unsigned(n)? > 1),
        None => Ok(false),
    }
}

/// The `<publisher>/<model>` upstream model of the `endpoints/openapi` route, keeping a
/// thinking suffix.
fn openapi_model(model: &str) -> String {
    match vertex_openapi::normalize_model(model) {
        normalized if normalized.is_empty() => model.to_owned(),
        normalized => normalized,
    }
}

/// `attempt` with another upstream model.
fn with_model<'a>(attempt: &Attempt<'a>, model: &'a str) -> Attempt<'a> {
    Attempt {
        credential: attempt.credential,
        cfg: attempt.cfg,
        model,
        headers: attempt.headers,
        resolved_model: attempt.resolved_model,
        identity: attempt.identity,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Map;

    use super::{Auth, Target, vertex};

    fn target(auth: Auth) -> Target {
        let models = vertex::models_url(&auth);
        Target { auth, models }
    }

    #[test]
    fn service_accounts_address_their_project_and_location() {
        let target = target(Auth::ServiceAccount {
            project: "proj".into(),
            location: "europe-west4".into(),
            account: Map::new(),
        });
        assert_eq!(
            target.models,
            "https://europe-west4-aiplatform.googleapis.com/v1/projects/proj/locations/europe-west4/publishers/google/models"
        );
        assert_eq!(
            target.resource("gemini-2.5-pro"),
            "projects/proj/locations/europe-west4/publishers/google/models/gemini-2.5-pro"
        );
        let global = super::Target {
            models: String::new(),
            auth: Auth::ServiceAccount {
                project: "p".into(),
                location: "global".into(),
                account: Map::new(),
            },
        };
        assert_eq!(
            vertex::models_url(&global.auth),
            "https://aiplatform.googleapis.com/v1/projects/p/locations/global/publishers/google/models"
        );
    }

    #[test]
    fn multi_region_locations_use_their_rep_hosts() {
        for location in ["us", "eu"] {
            let target = target(Auth::ServiceAccount {
                project: "p".into(),
                location: location.into(),
                account: Map::new(),
            });
            assert_eq!(
                target.models,
                format!(
                    "https://aiplatform.{location}.rep.googleapis.com/v1/projects/p/locations/{location}/publishers/google/models"
                )
            );
        }
    }

    #[test]
    fn api_keys_name_the_publisher_model() {
        for (base, models) in [
            ("", "https://aiplatform.googleapis.com/v1/publishers/google/models"),
            (
                "https://relay/v1beta1/",
                "https://relay/v1beta1/publishers/google/models",
            ),
            (
                "https://relay/x/publishers/acme/models",
                "https://relay/x/publishers/acme/models",
            ),
        ] {
            let target = target(Auth::ApiKey {
                key: "k".into(),
                base: base.into(),
            });
            assert_eq!(target.models, models, "{base}");
            let publisher = &models[models.find("publishers/").unwrap()..];
            assert_eq!(target.resource("m"), format!("{publisher}/m"), "{base}");
        }
    }
}
