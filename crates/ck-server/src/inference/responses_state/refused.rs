//! Why a Responses request is refused, in the Responses error shape.

use axum::response::Response;

#[derive(Debug)]
pub enum Refused {
    /// `conversation` is not served (owner ruling).
    Conversation,
    /// `previous_response_id` names nothing this caller may continue.
    NotFound,
    /// `background` with `store: false`: nothing could retrieve the response.
    Background,
    /// `generate: false` over HTTP, which has no connection to prepare.
    WarmUp,
    /// The stored turn holds what a continuation cannot carry back, such as media.
    Unsupported,
    TooLarge,
    Storage,
    StoreFull,
    /// Retrieval was asked for events by this query parameter; it answers one JSON object.
    Events(&'static str),
    Defect,
}

impl Refused {
    /// The client's answer, in the Responses error shape.
    pub fn response(&self) -> Response {
        use crate::{flow::Protocol, inference::errors};
        let protocol = Protocol::Responses { codex: false };
        let (status, message, kind, param, code) = match self {
            Self::Conversation => (
                400,
                "The conversation parameter is not supported; continue with previous_response_id or send the full input.",
                "invalid_request_error",
                "conversation",
                "unsupported_parameter",
            ),
            Self::NotFound => (
                400,
                "The previous response was not found; send the full conversation input without previous_response_id.",
                "invalid_request_error",
                "previous_response_id",
                "previous_response_not_found",
            ),
            Self::Background => (
                400,
                "A background response must be stored; send store: true or leave background unset.",
                "invalid_request_error",
                "background",
                "unsupported_parameter",
            ),
            Self::WarmUp => (
                400,
                "generate: false is accepted only on the Responses WebSocket; send the request without generate.",
                "invalid_request_error",
                "generate",
                "unsupported_parameter",
            ),
            Self::Unsupported => (
                400,
                "The previous response cannot be continued; send the full conversation input without previous_response_id.",
                "invalid_request_error",
                "previous_response_id",
                "unsupported_value",
            ),
            Self::TooLarge => return protocol.storage(errors::TOO_LARGE),
            Self::StoreFull => return protocol.storage(errors::BUSY),
            Self::Storage => (
                503,
                "Stream storage is exhausted.",
                "server_error",
                "",
                "stream.storage_exhausted",
            ),
            Self::Events(parameter) => (
                400,
                "Streaming retrieval of a response is not supported; omit stream and starting_after.",
                "invalid_request_error",
                *parameter,
                "unsupported_parameter",
            ),
            Self::Defect => (
                500,
                "The request could not be prepared.",
                "server_error",
                "",
                "server_error",
            ),
        };
        let mut detail = crate::http::gojson::Obj::new()
            .str("message", message)
            .str("type", kind);
        detail = if param.is_empty() {
            detail.raw("param", "null")
        } else {
            detail.str("param", param)
        };
        let detail = detail.str("code", code).finish();
        crate::http::respond::gin_json(status, crate::http::gojson::Obj::new().raw("error", &detail).finish())
    }
}

pub(super) fn stored_error(error: ck_stream::Error) -> Refused {
    match error {
        ck_stream::Error::StoreFull => Refused::StoreFull,
        ck_stream::Error::Gone => Refused::NotFound,
        ck_stream::Error::StorageExhausted => Refused::TooLarge,
        ck_stream::Error::Io(_) => Refused::Storage,
        _ => Refused::Defect,
    }
}
