//! Client wire choices for the shared inference engine. These do not select an upstream or
//! settle an attempt.
use axum::body::Bytes;
use axum::http::Uri;
use axum::response::Response;
use ck_provider::codec::event::Identity;
use ck_provider::codec::gemini::response::Framing;
use ck_provider::codec::{self, BodyMode, ClientCapability, Media, Operation, OwnedRequest, RequestIngress};
use ck_provider::format::Format;
use ck_stream::{Store, Writer};
use ck_translate::images;
use serde_json::Value;

mod egress;
pub(super) use egress::Egress;
mod left_out;

use crate::http::respond;
use crate::inference::{
    claude,
    dispatch::Failure,
    errors,
    videos::{self, Route as VideoRoute},
};

#[derive(Default)]
pub(super) struct MediaInput {
    pub(super) echo: Option<Vec<u8>>,
    pub(super) parts: Option<Vec<ck_provider::multipart::Part>>,
    pub(super) transcription: Option<ck_translate::audio::transcription::Upload>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Protocol {
    Chat,
    DeferredCreate,
    DeferredPoll,
    Video(VideoRoute),
    Anthropic,
    AnthropicCount,
    Gemini {
        stream: bool,
        operation: Operation,
    },
    Responses {
        codex: bool,
    },
    ResponsesCompact {
        codex: bool,
    },
    ResponsesCount,
    Search {
        codex: bool,
    },
    Speech {
        tts: bool,
    },
    Transcription,
    ImagePoll,
    Image {
        mode: images::Mode,
        stream: bool,
        delivery: images::Delivery,
    },
}

impl Protocol {
    pub(super) fn video_job<'a>(
        self,
        path: Option<&'a str>,
        input: &super::Input,
    ) -> Result<Option<&'a str>, Box<Response>> {
        let Protocol::Video(route @ (VideoRoute::NativePoll | VideoRoute::Content)) = self else {
            return Ok(None);
        };
        let id = path.unwrap_or_default().trim();
        if id.is_empty() {
            return Err(Box::new(respond::error_detail(
                400,
                "Invalid request: video_id is required",
                "invalid_request_error",
            )));
        }
        if route == VideoRoute::Content
            && let super::Input::Http { req, .. } = input
            && let Err(reason) = videos::check_content_variant(req.uri().query().unwrap_or_default())
        {
            return Err(Box::new(respond::error_detail(400, &reason, "invalid_request_error")));
        }
        Ok(Some(id))
    }

    pub(super) fn unbound_job(
        self,
        rt: &super::Runtime,
        registry: &super::Registry,
        snapshot: &super::RoutingSnapshot,
        id: &str,
    ) -> Failure {
        // A known model with an unbound job is refused locally, never reselected.
        let image = self == Self::ImagePoll;
        if image && let Err(error) = ck_provider::codec::images::validate_job_id(id) {
            return super::refused(error);
        }
        let model = if image {
            ck_provider::xai_media::IMAGE_MODEL
        } else {
            videos::XAI_MODEL
        };
        let (route, _) = super::candidate::route_match(
            registry,
            &snapshot.credentials,
            model,
            &snapshot.view.config().load_balancers,
        );
        if route.providers.is_empty() && route.load_balancer.is_none() {
            Failure::UnknownModel(model.to_owned())
        } else {
            Failure::Exec(if image {
                rt.executors.image_not_found(id)
            } else {
                rt.executors.video_not_found(id)
            })
        }
    }

    pub(super) fn path(self) -> &'static str {
        match self {
            Self::Chat | Self::DeferredCreate => "/v1/chat/completions",
            Self::DeferredPoll => "/v1/chat/deferred-completion/{request_id}",
            Self::Video(route) => route.path(),
            Self::Anthropic => "/v1/messages",
            Self::AnthropicCount => "/v1/messages/count_tokens",
            Self::Gemini { .. } => "/v1beta/models/*action",
            Self::Responses { codex: false } => "/v1/responses",
            Self::Responses { codex: true } => crate::inference::responses_state::CODEX_PATH,
            Self::ResponsesCount => "/v1/responses/input_tokens",
            Self::ResponsesCompact { codex: false } => "/v1/responses/compact",
            Self::ResponsesCompact { codex: true } => "/backend-api/codex/responses/compact",
            Self::Search { codex: false } => "/v1/alpha/search",
            Self::Search { codex: true } => "/backend-api/codex/alpha/search",
            Self::ImagePoll => "/v1/images/{request_id}",
            Self::Speech { tts: false } => "/v1/audio/speech",
            Self::Speech { tts: true } => "/v1/tts",
            Self::Transcription => "/v1/audio/transcriptions",
            Self::Image {
                mode: images::Mode::Generate,
                ..
            } => "/v1/images/generations",
            Self::Image {
                mode: images::Mode::Edit,
                ..
            } => "/v1/images/edits",
        }
    }

    pub(super) fn format(self) -> Format {
        match self {
            Self::Chat
            | Self::DeferredCreate
            | Self::DeferredPoll
            | Self::Video(_)
            | Self::Speech { .. }
            | Self::Transcription
            | Self::ImagePoll
            | Self::Search { .. }
            | Self::Image { .. } => Format::OpenAI,
            Self::Anthropic | Self::AnthropicCount => Format::Claude,
            Self::Gemini { .. } => Format::Gemini,
            Self::Responses { .. } | Self::ResponsesCompact { .. } | Self::ResponsesCount => Format::OpenAIResponse,
        }
    }

    pub(super) fn alt(self, uri: &Uri) -> claude::Alt {
        match self {
            Self::Gemini { .. } => claude::alt(uri.query().unwrap_or_default()),
            Self::ResponsesCompact { .. } => claude::Alt {
                upstream: Some("responses/compact".into()),
                ..Default::default()
            },
            _ => Default::default(),
        }
    }

    pub(super) fn request(self, mut body: Bytes, url_model: Option<String>) -> (bool, String, Bytes) {
        let (stream, model) = match self {
            // Only a literal `true` streams, and a model that is not a string has no name.
            Self::Chat | Self::DeferredCreate | Self::Responses { .. } => {
                let fields = claude::peek(&body);
                let model = fields.get("model").and_then(Value::as_str).unwrap_or_default();
                (
                    self != Self::DeferredCreate && fields.get("stream") == Some(&Value::Bool(true)),
                    model.to_owned(),
                )
            }
            Self::ResponsesCompact { .. } | Self::ResponsesCount => (
                false,
                crate::http::gojson::gjson_string(claude::peek(&body).get("model")),
            ),
            Self::DeferredPoll
            | Self::Video(_)
            | Self::Speech { .. }
            | Self::Transcription
            | Self::ImagePoll
            | Self::Search { .. } => (false, url_model.unwrap_or_default()),
            Self::Gemini { stream, .. } | Self::Image { stream, .. } => (stream, url_model.unwrap_or_default()),
            // A missing/literal-false stream
            // selects JSON. Restore the catalog's encoded model name in the upload as well.
            Self::Anthropic | Self::AnthropicCount => {
                let fields = claude::peek(&body);
                let raw = crate::http::gojson::gjson_string(fields.get("model"));
                let model = claude::resolve_dd(&raw);
                if model != raw
                    && let Ok(updated) = ck_provider::json::try_set_str(&body, "model", &model)
                {
                    body = Bytes::from(updated);
                }
                (
                    self == Self::Anthropic && !matches!(fields.get("stream"), None | Some(Value::Bool(false))),
                    model,
                )
            }
        };
        (stream, model, body)
    }

    pub(super) fn read_failed(self, rejection: &axum::extract::rejection::BytesRejection) -> Response {
        let (status, reason) = claude::read_error(rejection);
        self.invalid_body(status, &reason)
    }

    pub(super) fn invalid_body(self, status: u16, reason: &str) -> Response {
        let message = format!("Invalid request: {reason}");
        match self.format() {
            Format::Claude => crate::http::errors::anthropic(status, &message),
            Format::Gemini => crate::http::errors::gemini(status, reason),
            _ => respond::error_detail(status, &message, "invalid_request_error"),
        }
    }

    /// Early admission's refusal, in the API's own form.
    pub(super) fn refusal(self, refusal: &errors::Refusal) -> Response {
        match self.format() {
            Format::Claude => crate::http::errors::anthropic(refusal.status, refusal.message),
            Format::Gemini => crate::http::errors::gemini(refusal.status, refusal.message),
            _ => refusal.openai(),
        }
    }

    pub(super) fn admission_failure(self, failure: &Failure) -> Response {
        if let Failure::Exec(error) = failure
            && let Some(refusal) = errors::Refusal::storage(error)
        {
            return self.storage(refusal);
        }
        self.failure(failure)
    }

    pub(crate) fn storage(self, refusal: errors::Refusal) -> Response {
        let mut response = if refusal.status == 503 {
            self.busy()
        } else {
            self.refusal(&refusal)
        };
        response.extensions_mut().insert(refusal);
        response
    }

    pub(crate) fn busy(self) -> Response {
        let busy = errors::BUSY;
        let mut response = match self.format() {
            Format::Claude => crate::http::errors::anthropic_body(
                busy.status,
                serde_json::json!({
                    "type": "error", "error": {"type": "api_error", "message": busy.message,
                        "details": {"error_code": busy.code}}
                })
                .to_string(),
            ),
            Format::Gemini => respond::json(
                busy.status,
                "application/json",
                serde_json::json!({
                    "error": {"code": busy.status, "message": busy.message,
                        "status": ck_translate::gemini::egress::gemini_status(busy.status),
                        "details": [{"@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": busy.code}]}
                })
                .to_string(),
            ),
            _ => busy.openai(),
        };
        response.headers_mut().insert(axum::http::header::RETRY_AFTER, 1.into());
        response
    }

    pub(super) fn failure(self, failure: &Failure) -> Response {
        match self.format() {
            Format::Claude => errors::claude(failure),
            Format::Gemini => errors::gemini(failure),
            _ => errors::openai(failure),
        }
    }

    pub(super) fn operation(self) -> Operation {
        match self {
            Self::DeferredCreate => Operation::Media(Media::ChatDeferredCreate),
            Self::DeferredPoll => Operation::Media(Media::ChatDeferredRetrieve),
            Self::Speech { .. } => Operation::Media(Media::Speech),
            Self::Transcription => Operation::Media(Media::Transcription),
            Self::Video(route) => ck_translate::video::operation(route.action()),
            Self::ImagePoll => Operation::Media(Media::ImageRetrieve),
            Self::Image { mode, .. } => Operation::Media(match mode {
                images::Mode::Generate => Media::ImageGenerate,
                images::Mode::Edit => Media::ImageEdit,
            }),
            Self::AnthropicCount | Self::ResponsesCount => Operation::CountTokens,
            Self::ResponsesCompact { .. } => Operation::Compact,
            Self::Search { .. } => Operation::AlphaSearch,
            Self::Gemini { operation, .. } => operation,
            _ => Operation::Generate,
        }
    }

    pub(super) fn can_dispatch(
        self,
        rt: &super::Runtime,
        call: &super::Call,
        credential: &ck_provider::credential::Credential,
    ) -> bool {
        if self == Self::ImagePoll {
            let view = rt.control.view();
            // The key may be off or past its time by now: the request was admitted before.
            let listed = match &call.reference {
                Some(id) => (view.key(call.access.principal.as_bytes())).is_some_and(|key| key.id == *id),
                None => !view.requires_key(),
            };
            if !listed || crate::inference::images::disabled(view.config()) {
                return false;
            }
        }
        rt.store.can_dispatch(credential)
    }

    pub(super) fn is_deferred(self) -> bool {
        matches!(self, Self::DeferredCreate | Self::DeferredPoll)
    }

    pub(super) fn ingress(
        self,
        upload: &mut Writer,
        store: &Store,
        identity: Identity,
        limit: u64,
        call: &super::Call,
        (job, media): (Option<&str>, MediaInput),
    ) -> codec::Result<OwnedRequest> {
        let body = &call.body;
        macro_rules! decode {
            ($ingress:path $(, $model:expr)?) => {{
                let mut ingress = $ingress(upload, store, identity, self.operation(), $($model,)? limit)?;
                ingress.advance(upload, body)?;
                ingress.finish(upload, &ClientCapability)?;
                ingress.into_request()
            }};
        }
        match self {
            Self::Chat => decode!(ck_translate::chat::request::Ingress::new),
            Self::DeferredCreate | Self::DeferredPoll => {
                decode!(ck_translate::chat::request::deferred::Ingress::new).ok_or(codec::Error::Schema)
            }
            Self::Anthropic | Self::AnthropicCount => decode!(ck_translate::anthropic::request::Ingress::new),
            Self::Gemini { .. } => decode!(ck_translate::gemini::request::Ingress::new, &call.model),
            Self::Responses { .. } | Self::ResponsesCompact { .. } | Self::ResponsesCount => {
                decode!(ck_translate::responses::request::Ingress::new)
            }
            Self::Search { .. } => ck_translate::search::request(upload, identity, body),
            Self::ImagePoll => images::retrieve(upload, identity, job.unwrap_or_default()),
            Self::Image { mode, .. } => {
                if let Some(parts) = media.parts {
                    images::multipart_edit(upload, identity, &parts)
                } else {
                    images::request(upload, identity, mode, body)
                }
            }
            Self::Video(route) => {
                ck_translate::video::request(upload, identity, route.action(), job, body, media.echo.as_deref())
            }
            Self::Transcription => ck_translate::audio::transcription::request(
                upload,
                store,
                identity,
                media.transcription.ok_or(codec::Error::Schema)?,
            ),
            Self::Speech { .. } => {
                ck_translate::audio::request(upload, identity, body, crate::inference::speech::DECODED_LIMIT)
            }
        }
    }

    // Non-streaming framing counts bytes. Speech uses the same cursor as JSON but gets
    // its entity bytes and MIME from the audio egress.
    // A Gemini client asks for events with `alt=sse`; without it a stream is a JSON array.
    pub(super) fn framing(self, stream: bool, alt_sse: bool) -> Framing {
        match (stream, matches!(self, Self::Gemini { .. }) && !alt_sse) {
            (false, _) => Framing::Json,
            (true, false) => Framing::Sse,
            (true, true) => Framing::JsonArray,
        }
    }

    pub(super) fn egress(
        self,
        handle: &mut Writer,
        identity: Identity,
        framing: Framing,
        include_usage: bool,
        shown: Option<&str>,
    ) -> codec::Result<Egress> {
        let mode = if framing == Framing::Json {
            BodyMode::Buffered
        } else {
            BodyMode::Streaming
        };
        Ok(match self {
            Self::Chat => {
                let mut egress = ck_translate::chat::egress::Egress::new(
                    handle,
                    identity,
                    Operation::Generate,
                    mode,
                    include_usage,
                    left_out::chat,
                )?;
                if let Some(model) = shown {
                    egress.show_model(model);
                }
                Egress::Chat(egress)
            }
            Self::Anthropic | Self::AnthropicCount => {
                let mut egress = ck_translate::anthropic::egress::Egress::new(
                    handle,
                    identity,
                    self.operation(),
                    mode,
                    left_out::anthropic,
                )?;
                if let Some(model) = shown {
                    egress.show_model(model);
                }
                Egress::Anthropic(Box::new(egress))
            }
            Self::Gemini { operation, .. } => {
                let mut egress = ck_translate::gemini::egress::Egress::for_response(
                    handle,
                    identity,
                    operation,
                    framing,
                    left_out::gemini,
                )?;
                if let Some(model) = shown {
                    egress.show_model(model);
                }
                Egress::Gemini(Box::new(egress))
            }
            Self::DeferredCreate | Self::DeferredPoll => {
                Egress::Deferred(Box::new(ck_translate::chat::deferred_response(handle, Some(identity))))
            }
            Self::ResponsesCompact { .. } => {
                let id = codec::event::LocalId::new(&format!("resp_{}", identity.request_id.as_str()))?;
                let mut egress = responses_egress(handle, id, Operation::Compact, mode)?;
                if let Some(model) = shown {
                    egress.show_model(model);
                }
                Egress::Responses(egress)
            }
            Self::ResponsesCount => {
                Egress::ResponsesCount(ck_translate::responses::count::CountEgress::new(handle, Some(identity)))
            }
            Self::ImagePoll | Self::Image { .. } => self.image_egress(handle, identity)?,
            Self::Video(route) => video_egress(handle, identity, route),
            Self::Search { .. } => Egress::Search(Box::new(ck_translate::search::ResultEgress::new(
                handle,
                Some(identity),
            ))),
            Self::Speech { .. } | Self::Transcription => self.audio_egress(handle, identity),
            Self::Responses { .. } => return Err(codec::Error::Schema),
        })
    }
}

fn video_egress(handle: &mut Writer, identity: Identity, route: VideoRoute) -> Egress {
    if route == VideoRoute::Content {
        Egress::Audio(Box::new(ck_translate::audio::Egress::of(
            handle,
            Some(identity),
            "video",
        )))
    } else {
        Egress::Video(Box::new(ck_translate::video::JobEgress::new(
            handle,
            Some(identity),
            route.dialect(),
        )))
    }
}

type ResponsesEgress = ck_translate::responses::egress::Egress<fn(&'static str, u64)>;

pub(super) fn responses_egress(
    handle: &mut Writer,
    id: codec::event::LocalId,
    operation: Operation,
    mode: BodyMode,
) -> codec::Result<Box<ResponsesEgress>> {
    let diagnostic: fn(&'static str, u64) = left_out::responses;
    Ok(Box::new(ResponsesEgress::new(handle, id, operation, mode, diagnostic)?))
}

#[cfg(test)]
#[path = "image_poll_tests.rs"]
mod image_poll_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejected_body_reads_use_client_error_families() {
        use axum::{
            body::Body,
            extract::{FromRequest, Request},
        };

        let body = Body::from_stream(futures_util::stream::iter([Err::<Bytes, _>(
            crate::http::body_limit::TooLarge,
        )]));
        let rejection = Bytes::from_request(Request::new(body), &()).await.unwrap_err();
        let gemini = Protocol::Gemini {
            operation: Operation::Generate,
            stream: false,
        };
        for protocol in [
            Protocol::Chat,
            Protocol::Responses { codex: false },
            Protocol::Anthropic,
            gemini,
        ] {
            let response = protocol.read_failed(&rejection);
            assert_eq!(response.status(), 413);
            let expected = match protocol {
                Protocol::Anthropic => {
                    let id = response.headers()["request-id"].to_str().unwrap();
                    format!(r#"{{"type":"error","error":{{"type":"request_too_large","message":"Invalid request: http: request body too large"}},"request_id":"{id}"}}"#)
                }
                Protocol::Gemini { .. } => r#"{"error":{"code":413,"message":"http: request body too large","status":"RESOURCE_EXHAUSTED"}}"#.to_owned(),
                _ => r#"{"error":{"message":"Invalid request: http: request body too large","type":"invalid_request_error","param":null,"code":null}}"#.to_owned(),
            };
            assert_eq!(
                axum::body::to_bytes(response.into_body(), 1024).await.unwrap(),
                expected
            );
        }
    }

    #[test]
    fn only_gemini_uses_the_alt_query() {
        let uri = Uri::from_static("/?alt=json");
        for protocol in [Protocol::Chat, Protocol::Anthropic, Protocol::AnthropicCount] {
            assert!(protocol.alt(&uri).upstream.is_none());
            assert!(!protocol.alt(&Uri::from_static("/?alt=sse")).sse);
        }
        let gemini = Protocol::Gemini {
            operation: Operation::Generate,
            stream: true,
        };
        assert_eq!(gemini.alt(&uri).upstream.as_deref(), Some("json"));
        assert!(gemini.alt(&Uri::from_static("/?x=1")).absent);
        for path in ["/?alt=", "/?$alt=sse", "/?bad=%zz"] {
            assert!(!gemini.alt(&Uri::from_static(path)).absent);
        }
    }
}
