//! One transport and error policy for all three upstream protocols.

use bytes::Bytes;

use super::endpoint::Endpoint;
use super::{CopilotExecutor, PROVIDER, request, response};
use crate::codec::anthropic::request::{AnthropicCapability, Budget};
use crate::codec::client_tools::ClientTools;
use crate::codec::{self, BodyMode, Capability, Operation, RequestEgress, RequestView};
use crate::codec::{anthropic, chat, responses};
use crate::copilot_auth::api_address;
use crate::credential::Credential;
use crate::exec::{ExecError, FailureScope, copy, encoding, source, streaming};
use crate::openai_compat as compat;
use crate::openai_compat_exec::RelayIngress as Ingress;
use crate::proxy::{MAX_ERROR_BODY, read_all, request_once};
use crate::types::{Attempt, Counted, Execute, Request, Streams, Upstream};
use crate::upstream::{record_answer, record_failure, record_send};

/// The capability key of Copilot credentials.
pub const DESTINATION: &str = "copilot";

pub struct CopilotCapability {
    endpoints: Vec<String>,
    messages: AnthropicCapability,
    non_streaming_limit: Option<u64>,
}

impl CopilotCapability {
    fn endpoint(&self, source: &str) -> codec::Result<Endpoint> {
        Endpoint::choose(self.endpoints.iter().map(String::as_str), source).ok_or(codec::Error::Unsupported)
    }

    fn codecs(
        &self,
        endpoint: Endpoint,
        attempt: &Attempt<'_>,
        request: &Request<'_>,
        streams: Streams<'_>,
        stream: bool,
    ) -> codec::Result<(ck_stream::ScratchLease, Ingress)> {
        let validated = request.validated();
        let document = validated.view().document;
        let mode = if stream {
            BodyMode::Streaming
        } else {
            BodyMode::Buffered
        };
        let (destination, upstream_stream) = (DESTINATION, stream);
        let (owner, identity, operation, limit) = (
            streams.response,
            attempt.identity,
            Operation::Generate,
            compat::MAX_LINE as u64,
        );
        match endpoint {
            Endpoint::Chat => {
                let egress = chat::request::Egress {
                    destination,
                    upstream_stream,
                };
                let ingress =
                    chat::response::Ingress::reading(owner, streams.published, identity, operation, mode, limit)?
                        .with_tools(ClientTools::of(document)?)
                        .with_copilot_spelling();
                Ok((
                    egress.encode(&validated, streams.request)?,
                    Ingress::Chat(Box::new(ingress)),
                ))
            }
            Endpoint::Responses => {
                let egress = responses::request::Egress {
                    destination,
                    upstream_stream,
                };
                let ingress = responses::response::Ingress::new(owner, identity, operation, mode, limit)?;
                Ok((
                    egress.encode_for_model(&validated, streams.request, attempt.model)?,
                    Ingress::Responses(Box::new(ingress)),
                ))
            }
            Endpoint::Messages => {
                let egress = anthropic::request::Egress {
                    destination,
                    upstream_stream,
                    default_max_tokens: self
                        .messages
                        .default_max_tokens
                        .into_iter()
                        .chain(self.non_streaming_limit.filter(|_| !stream))
                        .min(),
                };
                let ingress = anthropic::response::Ingress::new(owner, identity, operation, mode, limit)?
                    .with_tools(anthropic::request_tools::client_tools(document)?);
                Ok((
                    egress.encode(&validated, streams.request)?,
                    Ingress::Anthropic(Box::new(ingress.into())),
                ))
            }
        }
    }
}

impl Capability for CopilotCapability {
    fn destination(&self) -> &'static str {
        DESTINATION
    }

    fn admits(&self, operation: Operation) -> bool {
        matches!(operation, Operation::Generate | Operation::CountTokens)
    }

    fn validate(&self, view: RequestView<'_>) -> codec::Result<()> {
        // A count is valid exactly when the generation it projects is.
        let view = RequestView {
            operation: Operation::Generate,
            ..view
        };
        match self.endpoint(source(view.document)?.as_str())? {
            Endpoint::Chat => chat::request::ChatCapability.validate(view),
            Endpoint::Responses => responses::request::validate::validate(view, DESTINATION),
            Endpoint::Messages => self.messages.validate(view),
        }
    }

    fn anthropic_budget(&self) -> Budget {
        self.messages.budget.clone()
    }
}

impl Execute for CopilotExecutor {
    type Capability = CopilotCapability;
    type Ingress = Ingress;

    fn capability(&self, attempt: &Attempt<'_>) -> CopilotCapability {
        let info = attempt.resolved_model.map(|model| &model.info);
        let endpoints = info
            .and_then(|info| info.raw.get("supported_endpoints"))
            .and_then(|value| value.as_array())
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        let limit = |name: &str| info.and_then(|info| info.raw.get(name)).and_then(|v| v.as_u64());
        let budget = Budget::BestEffort(info.and_then(|info| info.thinking.clone()).map(Into::into));
        CopilotCapability {
            endpoints,
            non_streaming_limit: limit("max_non_streaming_output_tokens").filter(|n| *n > 0),
            messages: AnthropicCapability {
                default_max_tokens: limit("outputTokenLimit"),
                allow_missing_max_tokens: false,
                budget,
                count_fragments: false,
                sampling: None,
                web_search: false,
            },
        }
    }

    async fn execute(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
    ) -> Result<Upstream<Ingress>, ExecError> {
        let capability = self.capability(attempt);
        let document = request.validated().view().document;
        let source = source(document).map_err(encoding)?.as_str();
        let endpoint = capability.endpoint(source).map_err(encoding)?;
        let (url, token) = self.target(attempt.credential, endpoint.path())?;
        let stream = streaming(document).map_err(encoding)?;
        let (lease, mut ingress) = capability
            .codecs(endpoint, attempt, request, streams, stream)
            .map_err(encoding)?;
        let upload = copy(&lease)?;
        drop(lease);
        let (body, turn) = request::body(attempt, &request.client, upload, stream, source, endpoint, &self.turns)?;
        if let Ingress::Responses(ingress) = &mut ingress {
            ingress.sent_tools(&body);
        }
        // Payload rules can raise or lower an explicit limit, so check the final upload.
        if endpoint == Endpoint::Messages
            && !stream
            && let Some(limit) = capability.non_streaming_limit
            && crate::json::get(&body, "max_tokens").uint() > limit
        {
            let message = format!(
                "copilot: max_tokens exceeds this model's non-streaming limit of {limit}; lower max_tokens or enable streaming"
            );
            return Err(ExecError::local(400, FailureScope::Request, message));
        }
        let headers = request::headers(&token, &turn, stream, request::has_image(&body), endpoint);
        let usage = request.client.usage;
        if usage.enabled() {
            usage.request(endpoint.format(), &body);
        }
        let body = Bytes::from(body);
        record_send(
            usage,
            true,
            attempt.credential,
            PROVIDER,
            &url,
            (headers.pairs(), &body),
        );
        let client = self.client(attempt.credential, attempt.cfg);
        let upstream = request_once(&client, wreq::Method::POST, &url, headers, Some(body), None)
            .await
            .inspect_err(|error| record_failure(usage, error))?;
        let (status, headers) = (upstream.status, upstream.headers);
        let answer = record_answer(usage, true, status, &headers, upstream.body);
        if (300..400).contains(&status) {
            let message = "upstream redirected the request";
            return Err(ExecError::local(502, FailureScope::Transport, message));
        }
        if !(200..300).contains(&status) {
            let answer = crate::pipeline::bounded_reply(answer, request.reply_limit);
            let body = read_all(answer, MAX_ERROR_BODY, true).await.unwrap_or_default();
            return Err(compat::status_error(status, headers, body));
        }
        let json = headers
            .get(http::header::CONTENT_TYPE)
            .is_some_and(|kind| kind.as_bytes().starts_with(b"application/json"));
        Ok(Upstream {
            status,
            body: response::checked(answer, headers.clone(), stream && !json),
            headers,
            ingress,
        })
    }

    async fn count_tokens(
        &self,
        _attempt: &Attempt<'_>,
        _request: &mut Request<'_>,
        _streams: Streams<'_>,
    ) -> Result<Counted<Ingress>, ExecError> {
        Err(crate::pipeline::local_count_refused())
    }

    async fn compact(
        &self,
        _attempt: &Attempt<'_>,
        _request: &mut Request<'_>,
        _streams: Streams<'_>,
    ) -> Result<Upstream<Ingress>, ExecError> {
        // [`CopilotCapability`] refuses it at the fence.
        Err(encoding(codec::Error::Unsupported))
    }
}

impl CopilotExecutor {
    /// Where `credential`'s requests go and the token they carry. Only a Copilot host over
    /// HTTPS is accepted, so the token cannot be sent anywhere else.
    pub(super) fn target(&self, credential: &Credential, path: &'static str) -> Result<(String, String), ExecError> {
        let filled = |key| credential.str(key).map(str::trim).filter(|value| !value.is_empty());
        let api = filled("base_url").and_then(|base| api_address(base, ""));
        let (Some(token), Some(api)) = (filled("access_token"), api) else {
            let message = "no usable Copilot token or address";
            return Err(ExecError::local(401, FailureScope::Credential, message));
        };
        let api = self.api_host.clone().unwrap_or(api);
        Ok((format!("{api}{path}"), token.to_owned()))
    }
}
