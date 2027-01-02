//! The Gemini API-key executor over the internal stream.
//!
//! Generation goes to `generateContent`, or `streamGenerateContent?alt=sse` when the upstream
//! streams, and a token count to `countTokens`, all under `{base}/v1beta/models/{model}`
//! through the Gemini request egress. The executor adjusts its own encoded upload, never the
//! client body: the model suffix's thinking, the body `model` when named or a forced alias
//! uses the no-alt wire, the count envelope, and the payload rules last. `gemini-interactions` credentials generate
//! through `gemini_interactions_exec` and count here.

mod compaction;

use std::time::Duration;

use crate::antigravity_auth::parse_retry_delay;
use crate::codec::client_tools::ClientTools;
use crate::codec::gemini::request::{Egress, GeminiCapability};
use crate::codec::gemini::response::Ingress;
use crate::codec::{self, BodyMode, Operation, RequestEgress};
use crate::exec::{ExecError, FailureScope, copy, encoding, requested_model, source, streaming};
use crate::format::Format;
use crate::json as gj;
use crate::thinking::{self, ModelCaps, RequestThinking, parse_suffix};
use bytes::Bytes;

use crate::gemini::{self, API_VERSION, GeminiExecutor, MAX_LINE};
use crate::google_wire::{self as wire, Method};
use crate::proxy::{self, GoHeaders};
use crate::types::{Attempt, Counted, Execute, GeminiWire, Request, Streams, Upstream};

/// The provider this executor serves through the pipeline.
pub const PROVIDER: &str = "gemini";

/// The request egress and capability key of the Gemini API.
const DESTINATION: &str = "gemini";

/// The member a `countTokens` body carries a whole generation request in.
pub(crate) const COUNT_WRAPPER: &str = "generateContentRequest";

impl Execute for GeminiExecutor {
    type Capability = GeminiCapability;
    type Ingress = Ingress;

    fn capability(&self, _attempt: &Attempt<'_>) -> GeminiCapability {
        GeminiCapability
    }

    async fn execute(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
    ) -> Result<Upstream<Ingress>, ExecError> {
        let summary = crate::responses_compaction::request::summary_operation(request.validated().view().document)
            .map_err(encoding)?
            .is_some();
        let stream = match request.gemini_wire {
            GeminiWire::ForcedAliasNoAlt => request
                .client
                .streaming
                .expect("native Gemini action supplies stream mode"),
            GeminiWire::Canonical => streaming(request.validated().view().document).map_err(encoding)?,
        };
        let egress = Egress {
            destination: DESTINATION,
            upstream_stream: stream && !summary,
        };
        let upload = copy(&egress.encode(&request.validated(), streams.request).map_err(encoding)?)?;
        let call = Call::new(attempt, request, PROVIDER, wire::model_name)?;
        let body = call.generate_with_summary(upload, summary)?;
        let mode = if stream {
            BodyMode::Streaming
        } else {
            BodyMode::Buffered
        };
        let ingress = Ingress::new(
            streams.response,
            attempt.identity,
            Operation::Generate,
            if summary { BodyMode::Buffered } else { mode },
            MAX_LINE as u64,
        )
        .map_err(encoding)?;
        let ingress = if summary {
            ingress.with_summary(call.base_model.clone(), mode)
        } else {
            ingress.with_tools(
                ClientTools::of(request.validated().view().document).map_err(encoding)?,
                call.foreign(),
            )
        };
        let method = if stream && !summary {
            Method::StreamGenerate
        } else {
            Method::Generate
        };
        request.client.usage.mark_sent();
        let upstream = self.send(&call, method, body).await?;
        Ok(Upstream {
            status: upstream.status,
            headers: upstream.headers,
            body: upstream.body,
            ingress,
        })
    }

    async fn count_tokens(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
    ) -> Result<Counted<Ingress>, ExecError> {
        self.count(attempt, request, streams, DESTINATION).await
    }

    /// Gemini has no native compact; [`GeminiCapability`] refuses it at the fence.
    async fn compact(
        &self,
        _attempt: &Attempt<'_>,
        _request: &mut Request<'_>,
        _streams: Streams<'_>,
    ) -> Result<Upstream<Ingress>, ExecError> {
        Err(encoding(codec::Error::Unsupported))
    }
}

impl GeminiExecutor {
    /// A `countTokens` call for a request fenced for `destination`: Gemini's own, or
    /// Interactions', whose keys count here.
    pub(crate) async fn count(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
        destination: &'static str,
    ) -> Result<Counted<Ingress>, ExecError> {
        let egress = Egress {
            destination,
            upstream_stream: false,
        };
        let upload = copy(&egress.encode(&request.validated(), streams.request).map_err(encoding)?)?;
        let call = Call::new(attempt, request, PROVIDER, wire::model_name)?;
        let body = call.count(upload)?;
        let ingress = Ingress::new(
            streams.response,
            attempt.identity,
            Operation::CountTokens,
            BodyMode::Buffered,
            MAX_LINE as u64,
        )
        .map_err(encoding)?;
        let upstream = self.send(&call, Method::CountTokens, body).await?;
        Ok(Counted::Upstream(Upstream {
            status: upstream.status,
            headers: upstream.headers,
            body: upstream.body,
            ingress,
        }))
    }

    /// Posts `body` to the model's `method` with the credential's key and custom headers; a
    /// non-2xx answer is the attempt's failure with the upstream's status and body as received.
    async fn send(&self, call: &Call<'_>, method: Method, body: Vec<u8>) -> Result<proxy::Upstream, ExecError> {
        let credential = call.attempt.credential;
        let models = format!("{}/{API_VERSION}/models", gemini::base_url(credential));
        let url = wire::model_url(&models, &call.base_model, method);
        let headers = call.google_key_headers();
        check_url(&url)?;
        let http = self.client(credential, call.attempt.cfg);
        let upstream = proxy::send(&http, &url, headers, Bytes::from(body), None).await?;
        if (200..300).contains(&upstream.status) {
            return Ok(upstream);
        }
        Err(refused(upstream).await)
    }
}

/// Refuses URLs whose host the HTTP client would read differently from the credential check.
pub(crate) fn check_url(url: &str) -> Result<(), ExecError> {
    crate::endpoint_url::new_request(url)?;
    match crate::endpoint_url::transport_refusal(url) {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// A non-2xx answer as the attempt's failure: the upstream's status, and its body as
/// received, an empty one included.
pub(crate) async fn refused(upstream: proxy::Upstream) -> ExecError {
    let status = upstream.status;
    let body = proxy::read_all(upstream.body, proxy::MAX_ERROR_BODY, true)
        .await
        .unwrap_or_default();
    // A rate limit's own delay; a zero one is no hint.
    let retry_after = (status == 429)
        .then(|| parse_retry_delay(&upstream.headers, &body, Duration::MAX))
        .flatten()
        .filter(|delay| !delay.is_zero());
    ExecError {
        status,
        scope: crate::upstream::scope_for(status),
        body,
        headers: Box::default(),
        retry_after,
        direct: false,
        addon: None,
        upstream: true,
        stream_failure: None,
        reported_error: None,
    }
}

/// One attempt's facts the upload adjustments and the send read.
pub(crate) struct Call<'r> {
    attempt: &'r Attempt<'r>,
    request: &'r Request<'r>,
    /// The executor payload rules name.
    executor: &'static str,
    /// The upstream model without its thinking suffix.
    pub(crate) base_model: String,
    /// The upstream model's resource name, as request bodies name it.
    resource: String,
    /// The model the client asked for, as payload rules match it.
    requested: String,
    /// The client's protocol, named as payload rules name it.
    pub(crate) source: &'static str,
    /// The upstream protocol, named as thinking and payload rules name it.
    protocol: &'static str,
}

impl<'r> Call<'r> {
    /// `resource` names the upstream model (without its thinking suffix) in request bodies.
    pub(crate) fn new(
        attempt: &'r Attempt<'r>,
        request: &'r Request<'r>,
        executor: &'static str,
        resource: impl FnOnce(&str) -> String,
    ) -> Result<Self, ExecError> {
        let document = request.validated().view().document;
        let base_model = parse_suffix(attempt.model).model_name.trim().to_owned();
        Ok(Self {
            attempt,
            request,
            executor,
            resource: resource(&base_model),
            base_model,
            requested: requested_model(document).map_err(encoding)?,
            source: source(document).map_err(encoding)?.as_str(),
            protocol: Format::Gemini.as_str(),
        })
    }

    pub(crate) fn attempt(&self) -> &'r Attempt<'r> {
        self.attempt
    }

    pub(crate) fn request(&self) -> &'r Request<'r> {
        self.request
    }

    pub(crate) fn foreign(&self) -> bool {
        self.source != Format::Gemini.as_str()
    }

    pub(crate) fn google_key_headers(&self) -> GoHeaders {
        let credential = self.attempt.credential;
        let client = &self.request.client;
        let mut headers = GoHeaders::new();
        headers.set("Content-Type", "application/json");
        wire::api_key(&mut headers, gemini::api_key(credential));
        let session = crate::session::cpa_session_id(client.session);
        for (name, value) in crate::headers::custom_headers(&credential.attributes, client.headers, session.as_deref())
        {
            headers.set(&name, value);
        }
        headers.set("User-Agent", "cooker");
        headers
    }

    /// The same call to an upstream speaking `protocol` (`interactions` for the Interactions
    /// executors), which thinking and payload rules name.
    pub(crate) fn speaking(mut self, protocol: &'static str) -> Self {
        self.protocol = protocol;
        self
    }

    /// A generation body: the suffix's thinking, the upstream model, then the payload rules.
    pub(crate) fn generate(&self, upload: Vec<u8>) -> Result<Vec<u8>, ExecError> {
        self.generate_with_summary(upload, false)
    }

    fn generate_with_summary(&self, upload: Vec<u8>, summary: bool) -> Result<Vec<u8>, ExecError> {
        let mut upload = upload;
        let declarations = if summary {
            compaction::disable_tools(&mut upload)
        } else {
            None
        };
        let baseline = self.baseline("", &upload);
        let mut body = self.thinking(&self.attempt.credential.provider, upload)?;
        if self.request.gemini_wire == GeminiWire::ForcedAliasNoAlt {
            gj::set_str(&mut body, "model", &self.base_model);
        } else if gj::get(&body, "model").exists() {
            self.name_model(&mut body, "model");
        }
        if !summary {
            ask_server_tool_invocations(&mut body);
        }
        let body = self.rules("", baseline.as_deref().unwrap_or_default(), body)?;
        if summary && !compaction::tools_disabled(&body, declarations.as_deref()) {
            return Err(ExecError::local(
                400,
                FailureScope::Request,
                "Compaction requires disabled tools",
            ));
        }
        Ok(body)
    }

    /// A `countTokens` body, shaped in generation's order: the upstream model, then the
    /// payload rules last. Only `contents` may stand alone; a count of anything more (a
    /// system instruction, tools, configuration) carries the whole generation request in
    /// `generateContentRequest`, which names its model unless a payload rule already did.
    fn count(&self, upload: Vec<u8>) -> Result<Vec<u8>, ExecError> {
        let mut body = upload;
        if gj::get(&body, COUNT_WRAPPER).exists() {
            let baseline = self.baseline(COUNT_WRAPPER, &body);
            self.name_model(&mut body, &format!("{COUNT_WRAPPER}.model"));
            return self.rules(COUNT_WRAPPER, baseline.as_deref().unwrap_or_default(), body);
        }
        let baseline = self.baseline("", &body);
        if gj::get(&body, "model").exists() {
            self.name_model(&mut body, "model");
        }
        let mut body = self.rules("", baseline.as_deref().unwrap_or_default(), body)?;
        let mut contents_only = true;
        gj::parse(&body).each(|key, _| {
            contents_only = key.str() == "contents";
            contents_only
        });
        if contents_only {
            return Ok(body);
        }
        if !gj::get(&body, "model").exists() {
            self.name_model(&mut body, "model");
        }
        Ok([format!("{{\"{COUNT_WRAPPER}\":").as_bytes(), &body, b"}"].concat())
    }

    /// The model suffix's thinking on the upload, which is already in the upstream protocol;
    /// `provider` names the thinking applier family.
    pub(crate) fn thinking(&self, provider: &str, upload: Vec<u8>) -> Result<Vec<u8>, ExecError> {
        let caps = self.attempt.resolved_model.map(|r| ModelCaps::from(&r.info));
        thinking::apply_request_thinking(
            &RequestThinking {
                payload: None,
                original: None,
                model: self.attempt.model,
                from: self.protocol,
                to: self.protocol,
                provider,
                resolved: caps.as_ref().map(Some),
                has_request_transformer: false,
                updates_changed: false,
            },
            upload,
        )
        .map_err(|e| ExecError::local(e.status(), FailureScope::Request, e.message))
    }

    /// Names the upstream model at `path`, as the URL does.
    pub(crate) fn name_model(&self, body: &mut Vec<u8>, path: &str) {
        if gj::get(body, path).str() != self.resource {
            gj::set_str(body, path, &self.resource);
        }
    }

    /// What the default payload rules check of `body` under `root`, kept until they run
    /// (`Rules::baseline`); `None` without default rules.
    pub(crate) fn baseline(&self, root: &str, body: &[u8]) -> Option<Vec<u8>> {
        crate::payload::Rules::of(self.attempt.cfg).baseline(root, body)
    }

    /// The configured payload rules under `root`, the last change to the body.
    pub(crate) fn rules(&self, root: &str, original: &[u8], body: Vec<u8>) -> Result<Vec<u8>, ExecError> {
        let rules = crate::payload::Rules::of(self.attempt.cfg);
        let body = crate::payload::apply(
            &rules,
            &crate::payload::Request {
                target_executor: self.executor,
                model: &self.base_model,
                requested_model: &self.requested,
                protocol: self.protocol,
                from_protocol: self.source,
                root,
                original,
                request_path: self.request.client.route,
                headers: Some(self.request.client.headers),
            },
            body,
        )?;
        if !root.is_empty() {
            return Ok(body);
        }
        Ok(thinking::normalize_after_payload_rules(
            &rules,
            body,
            &self.base_model,
            self.protocol,
            &self.attempt.credential.provider,
            || self.attempt.resolved_model.map(|r| ModelCaps::from(&r.info)),
        ))
    }
}

/// Gemini refuses function declarations beside its built-in tools unless the request asks to
/// see the server's own tool calls; a value the caller sent stays.
fn ask_server_tool_invocations(body: &mut Vec<u8>) {
    const BUILT_IN: &[&str] = &[
        "googleSearch",
        "google_search",
        "codeExecution",
        "code_execution",
        "urlContext",
        "url_context",
    ];
    const FLAG: &str = "toolConfig.includeServerSideToolInvocations";
    let tools = gj::get(body, "tools").array();
    let declares = |name: &str| tools.iter().any(|tool| tool.get(name).exists());
    let mixed = declares("functionDeclarations") && BUILT_IN.iter().any(|name| declares(name));
    drop(tools);
    if mixed
        && !gj::get(body, FLAG).exists()
        && !gj::get(body, "toolConfig.include_server_side_tool_invocations").exists()
    {
        gj::set_bool(body, FLAG, true);
    }
}
