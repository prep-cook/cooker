//! Client wire choices for the shared inference engine. These do not select an upstream or
//! settle an attempt.
use axum::body::Bytes;
use axum::http::{HeaderValue, Uri};
use axum::response::Response;
use ck_provider::codec::event::Identity;
use ck_provider::codec::gemini::response::Framing;
use ck_provider::codec::{
    self, BodyMode, ClientCapability, Media, Operation, OwnedRequest, RequestIngress, ResponseEgress,
};
use ck_provider::format::Format;
use ck_stream::{Lease, ScratchLease, Store, Writer};
use ck_translate::images;
use serde_json::Value;

use crate::http::respond;
use crate::inference::{
    claude,
    dispatch::Failure,
    errors,
    videos::{self, Route as VideoRoute},
};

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
    Speech {
        tts: bool,
    },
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
        let Protocol::Video(route @ (VideoRoute::OpenAiPoll | VideoRoute::NativePoll | VideoRoute::Content)) = self
        else {
            return Ok(None);
        };
        let id = path.unwrap_or_default().trim();
        if id.is_empty() {
            return Err(Box::new(respond::error_detail(
                400,
                if route == VideoRoute::NativePoll {
                    "Invalid request: request_id is required"
                } else {
                    "Invalid request: video_id is required"
                },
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
            crate::inference::images::XAI_DEFAULT_MODEL
        } else {
            videos::XAI_MODEL
        };
        let (route, _) = super::candidate::route_match(
            registry,
            &snapshot.credentials,
            model,
            snapshot.view.config().load_balancers(),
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
            Self::Gemini { .. } => "/v1beta/models/{*action}",
            Self::Responses { codex: false } => "/v1/responses",
            Self::Responses { codex: true } => crate::inference::responses_state::CODEX_PATH,
            Self::ResponsesCount => "/v1/responses/input_tokens",
            Self::ResponsesCompact { codex: false } => "/v1/responses/compact",
            Self::ResponsesCompact { codex: true } => "/backend-api/codex/responses/compact",
            Self::ImagePoll => "/v1/images/{request_id}",
            Self::Speech { tts: false } => "/v1/audio/speech",
            Self::Speech { tts: true } => "/v1/tts",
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
            | Self::ImagePoll
            | Self::Image { .. } => Format::OpenAI,
            Self::Anthropic | Self::AnthropicCount => Format::Claude,
            Self::Gemini { .. } => Format::Gemini,
            Self::Responses { .. } | Self::ResponsesCompact { .. } | Self::ResponsesCount => Format::OpenAIResponse,
        }
    }

    pub(super) fn alt(self, uri: &Uri) -> Option<String> {
        match self {
            Self::ResponsesCompact { .. } => Some("responses/compact".into()),
            Self::Chat
            | Self::DeferredCreate
            | Self::DeferredPoll
            | Self::Video(_)
            | Self::Responses { .. }
            | Self::ResponsesCount
            | Self::Speech { .. }
            | Self::ImagePoll
            | Self::Image { .. } => None,
            _ => claude::alt(uri.query().unwrap_or_default()),
        }
    }

    pub(super) fn gemini_generate_without_alt(self, uri: &Uri) -> bool {
        matches!(
            self,
            Self::Gemini {
                operation: Operation::Generate,
                ..
            }
        ) && crate::net::access::query_without_alt(uri.query())
    }

    pub(super) fn request(self, mut body: Bytes, url_model: Option<String>) -> (bool, String, Bytes) {
        let (stream, model) = match self {
            Self::Chat | Self::DeferredCreate | Self::Responses { .. } => {
                let value = serde_json::from_slice::<Value>(&body).ok();
                let field = |name: &str| value.as_ref().and_then(|v| v.get(name));
                (
                    self != Self::DeferredCreate && field("stream") == Some(&Value::Bool(true)),
                    field("model").and_then(Value::as_str).unwrap_or_default().to_owned(),
                )
            }
            Self::ResponsesCompact { .. } | Self::ResponsesCount => (
                false,
                crate::http::gojson::gjson_string(claude::peek(&body).get("model")),
            ),
            Self::DeferredPoll | Self::Video(_) | Self::Speech { .. } | Self::ImagePoll => {
                (false, url_model.unwrap_or_default())
            }
            Self::Gemini { stream, .. } | Self::Image { stream, .. } => (stream, url_model.unwrap_or_default()),
            // Source: 546ca49d inference/claude.rs::handle. A missing/literal-false stream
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
        match self {
            Self::Chat
            | Self::DeferredCreate
            | Self::DeferredPoll
            | Self::Video(_)
            | Self::Responses { .. }
            | Self::ResponsesCompact { .. }
            | Self::ResponsesCount
            | Self::Speech { .. }
            | Self::ImagePoll
            | Self::Image { .. } => claude::read_failed(rejection),
            _ => {
                let (status, reason) = claude::read_error(rejection);
                self.invalid_body(status, &reason)
            }
        }
    }

    pub(super) fn invalid_body(self, status: u16, reason: &str) -> Response {
        let message = format!("Invalid request: {reason}");
        if self == Self::Video(VideoRoute::OpenAiCreate) {
            return videos::failed(status, "", &message);
        }
        match self {
            Self::Chat
            | Self::DeferredCreate
            | Self::DeferredPoll
            | Self::Video(_)
            | Self::Responses { .. }
            | Self::ResponsesCompact { .. }
            | Self::ResponsesCount
            | Self::Speech { .. }
            | Self::ImagePoll
            | Self::Image { .. } => respond::error_detail(status, &message, "invalid_request_error"),
            Self::Anthropic | Self::AnthropicCount => crate::http::errors::anthropic(status, &message),
            Self::Gemini { .. } => crate::http::errors::gemini(status, reason),
        }
    }

    pub(super) fn failure(self, failure: &Failure) -> Response {
        match self {
            Self::Chat
            | Self::DeferredCreate
            | Self::DeferredPoll
            | Self::Video(_)
            | Self::Responses { .. }
            | Self::ResponsesCompact { .. }
            | Self::ResponsesCount
            | Self::Speech { .. }
            | Self::ImagePoll
            | Self::Image { .. } => errors::openai(failure),
            Self::Anthropic | Self::AnthropicCount => errors::claude(failure),
            Self::Gemini { .. } => errors::gemini(failure),
        }
    }

    pub(super) fn operation(self) -> Operation {
        match self {
            Self::DeferredCreate => Operation::Media(Media::ChatDeferredCreate),
            Self::DeferredPoll => Operation::Media(Media::ChatDeferredRetrieve),
            Self::Speech { .. } => Operation::Media(Media::Speech),
            Self::Video(route) => ck_translate::video::operation(route.action()),
            Self::ImagePoll => Operation::Media(Media::ImageRetrieve),
            Self::Image { mode, .. } => Operation::Media(match mode {
                images::Mode::Generate => Media::ImageGenerate,
                images::Mode::Edit => Media::ImageEdit,
            }),
            Self::AnthropicCount | Self::ResponsesCount => Operation::CountTokens,
            Self::ResponsesCompact { .. } => Operation::Compact,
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
            if crate::inference::images::disabled(view.config())
                || !view
                    .resolve(call.access.principal.as_bytes())
                    .is_some_and(|record| super::responses_state::scope(record, &call.access) == call.scope)
            {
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
        video: (Option<&str>, Option<&[u8]>),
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
            Self::ImagePoll => images::retrieve(upload, identity, video.0.unwrap_or_default()),
            Self::Image { mode, .. } => {
                let form = if mode == images::Mode::Edit {
                    crate::inference::images::edit_content_type(&call.headers).map_err(|_| codec::Error::Schema)?
                } else {
                    None
                };
                if let Some(content_type) = form {
                    images::multipart_edit(upload, store, identity, &content_type, body)
                } else {
                    images::request(upload, identity, mode, body)
                }
            }
            Self::Video(route) => {
                ck_translate::video::request(upload, identity, route.action(), video.0, body, video.1)
            }
            Self::Speech { .. } => {
                ck_translate::audio::request(upload, identity, body, crate::inference::speech::DECODED_LIMIT)
            }
        }
    }

    // Non-streaming framing counts bytes. Speech uses the same cursor as JSON but gets
    // its entity bytes and MIME from the audio egress.
    pub(super) fn framing(self, stream: bool, array: bool) -> Framing {
        match (stream, matches!(self, Self::Gemini { .. }) && array) {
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
                    |_| {},
                )?;
                if let Some(model) = shown {
                    egress.show_model(model);
                }
                Egress::Chat(egress)
            }
            Self::Anthropic | Self::AnthropicCount => {
                let mut egress =
                    ck_translate::anthropic::egress::Egress::new(handle, identity, self.operation(), mode, |_| {})?;
                if let Some(model) = shown {
                    egress.show_model(model);
                }
                Egress::Anthropic(Box::new(egress))
            }
            Self::Gemini { operation, .. } => {
                let mut egress =
                    ck_translate::gemini::egress::Egress::for_response(handle, identity, operation, framing, |_| {})?;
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
            Self::Speech { .. } => Egress::Audio(Box::new(ck_translate::audio::Egress::new(handle, Some(identity)))),
            Self::Responses { .. } => return Err(codec::Error::Schema),
        })
    }

    fn image_egress(self, handle: &mut Writer, identity: Identity) -> codec::Result<Egress> {
        let (format, delivery) = match self {
            Self::ImagePoll => (images::Format::Json, images::Delivery::Base64),
            Self::Image { mode, stream, delivery } => {
                let format = match (stream, mode) {
                    (false, _) => images::Format::Json,
                    (true, images::Mode::Generate) => images::Format::GenerationEvents,
                    (true, images::Mode::Edit) => images::Format::EditEvents,
                };
                (format, delivery)
            }
            _ => unreachable!(),
        };
        let egress = Box::new(images::Egress::new(handle, Some(identity), format, delivery)?);
        Ok(if self == Self::ImagePoll {
            Egress::ImagePoll(egress)
        } else {
            Egress::Images(egress)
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
    let producer = codec::identity::Producer {
        // Source: crates/ck-server/src/inference/streams/protocol.rs@546ca49d.
        // Provenance is recorded in request history, not the public envelope.
        provider: codec::event::LocalId::new("unknown")?,
        credential: [0; 32],
    };
    let ignore: fn(&'static str, u64) = |_, _| {};
    Ok(Box::new(ResponsesEgress::new(
        handle, id, producer, operation, mode, ignore,
    )?))
}

// Keep Chat inline so the larger client protocols add no allocation to the Chat path.
#[allow(clippy::large_enum_variant)]
pub(super) enum Egress {
    Chat(ck_translate::chat::egress::Egress),
    Anthropic(Box<ck_translate::anthropic::egress::Egress>),
    Gemini(Box<ck_translate::gemini::egress::Egress>),
    Responses(Box<ResponsesEgress>),
    ResponsesCount(ck_translate::responses::count::CountEgress),
    Deferred(Box<ck_translate::audio::Egress>),
    Audio(Box<ck_translate::audio::Egress>),
    Images(Box<images::Egress>),
    ImagePoll(Box<images::Egress>),
    Video(Box<ck_translate::video::JobEgress>),
}

/// Source: 546ca49d inference/streams/protocol.rs::text.
fn media_type(doc: &codec::document::Document, node: usize) -> codec::Result<String> {
    let mut text = String::new();
    let mut chars = doc.chars(node)?;
    while let Some(c) = chars.next_scalar()? {
        text.push(c);
    }
    Ok(text)
}

impl Egress {
    /// Source: 546ca49d inference/streams/protocol.rs::ProtocolEgress::typed.
    pub(super) fn typed(&self) -> bool {
        match self {
            Self::Audio(egress) => egress.content_type().is_ok_and(|mime| mime.is_some()),
            Self::ImagePoll(egress) => egress.decided(),
            _ => true,
        }
    }

    pub(super) fn response_head(&self, framing: Framing) -> (axum::http::StatusCode, HeaderValue) {
        let status = match self {
            Self::ImagePoll(egress) if egress.status() == 202 => axum::http::StatusCode::ACCEPTED,
            _ => axum::http::StatusCode::OK,
        };
        (status, self.content_type(framing))
    }

    /// Source: 546ca49d inference/streams/protocol.rs::ProtocolEgress::content_type.
    fn content_type(&self, framing: Framing) -> HeaderValue {
        if let Self::Audio(egress) = self {
            if let Ok(Some((doc, node))) = egress.content_type()
                && let Ok(mime) = media_type(doc, node)
                && let Ok(value) = HeaderValue::from_str(&mime)
            {
                return value;
            }
            return HeaderValue::from_static("application/octet-stream");
        }
        HeaderValue::from_static(match framing {
            Framing::Sse => "text/event-stream",
            Framing::Json | Framing::JsonArray => "application/json",
        })
    }

    pub(super) fn advance(
        &mut self,
        owner: &mut Writer,
        record: Lease,
        emit: impl FnMut(ScratchLease) -> codec::Result<()>,
    ) -> codec::Result<()> {
        match self {
            Self::Chat(egress) => egress.advance(owner, record, emit),
            Self::Anthropic(egress) => egress.advance(owner, record, emit),
            Self::Gemini(egress) => egress.advance(owner, record, emit),
            Self::Responses(egress) => egress.advance(owner, record, emit),
            Self::ResponsesCount(egress) => egress.advance(owner, record, emit),
            Self::Images(egress) | Self::ImagePoll(egress) => egress.advance(owner, record, emit),
            Self::Video(egress) => egress.advance(owner, record, emit),
            Self::Deferred(egress) | Self::Audio(egress) => egress.advance(owner, record, emit),
        }
    }

    pub(super) fn finish(&mut self) -> codec::Result<()> {
        match self {
            Self::Chat(egress) => egress.finish(),
            Self::Anthropic(egress) => egress.finish(),
            Self::Gemini(egress) => egress.finish(),
            Self::Responses(egress) => egress.finish(),
            Self::ResponsesCount(egress) => egress.finish(),
            Self::Images(egress) | Self::ImagePoll(egress) => egress.finish(),
            Self::Video(egress) => egress.finish(),
            Self::Deferred(egress) | Self::Audio(egress) => egress.finish(),
        }
    }
}

#[cfg(test)]
#[path = "image_poll_tests.rs"]
mod image_poll_tests;
