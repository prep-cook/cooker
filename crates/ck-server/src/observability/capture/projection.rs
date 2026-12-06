//! Closed vocabulary for capture. Tap adapters must classify borrowed inputs here or
//! before constructing these facts; none of these types can carry wire text or bytes.

mod failure;
pub(crate) use failure::{AttemptFailure, Rejection};

use std::num::NonZeroU32;

use axum::http::{HeaderMap, Method, StatusCode, header};
use ck_provider::codec::event::Kind;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Route {
    #[serde(rename = "/v1/live")]
    LiveCall,
    #[serde(rename = "/v1/realtime/calls")]
    RealtimeCall,
    #[serde(rename = "/v1/realtime/calls/{call_id}/hangup")]
    RealtimeHangup,
    #[serde(rename = "/v1/messages")]
    Messages,
    #[serde(rename = "/v1/messages/count_tokens")]
    CountTokens,
    #[serde(rename = "/v1/chat/completions")]
    ChatCompletions,
    #[serde(rename = "/v1/responses")]
    Responses,
    #[serde(rename = "/backend-api/codex/responses")]
    CodexResponses,
    #[serde(rename = "/v1beta/models/{*action}")]
    GeminiModelAction,
    Unmatched,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub(crate) enum HttpMethod {
    Get,
    Post,
    Head,
    Delete,
    Options,
    #[serde(rename = "other")]
    Other,
}

impl From<&Method> for HttpMethod {
    fn from(method: &Method) -> Self {
        match *method {
            Method::GET => Self::Get,
            Method::POST => Self::Post,
            Method::HEAD => Self::Head,
            Method::DELETE => Self::Delete,
            Method::OPTIONS => Self::Options,
            _ => Self::Other,
        }
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct HttpStatus(u16);

impl From<StatusCode> for HttpStatus {
    fn from(status: StatusCode) -> Self {
        Self(status.as_u16())
    }
}

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
pub(crate) struct HeaderPresence {
    authorization: bool,
    api_key: bool,
    goog_api_key: bool,
    cookie: bool,
    set_cookie: bool,
    stream_id: bool,
    stream_cursor: bool,
    turn_state: bool,
    upgrade: bool,
    content_type: bool,
    content_encoding: bool,
    content_length: bool,
}

impl From<&HeaderMap> for HeaderPresence {
    fn from(headers: &HeaderMap) -> Self {
        Self {
            authorization: headers.contains_key(header::AUTHORIZATION),
            api_key: headers.contains_key("x-api-key"),
            goog_api_key: headers.contains_key("x-goog-api-key"),
            cookie: headers.contains_key(header::COOKIE),
            set_cookie: headers.contains_key(header::SET_COOKIE),
            stream_id: headers.contains_key("x-ck-stream-id"),
            stream_cursor: headers.contains_key("x-ck-stream-cursor"),
            turn_state: headers.contains_key("x-codex-turn-state"),
            upgrade: headers.contains_key(header::UPGRADE),
            content_type: headers.contains_key(header::CONTENT_TYPE),
            content_encoding: headers.contains_key(header::CONTENT_ENCODING),
            content_length: headers.contains_key(header::CONTENT_LENGTH),
        }
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Framing {
    Json,
    Sse,
    WebSocket,
    Media,
    Empty,
    Other,
    Unknown,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LengthBucket {
    Empty,
    Bytes1To255,
    Bytes256To4096,
    Bytes4097To65536,
    Over65536Bytes,
    Unknown,
}

impl From<Option<usize>> for LengthBucket {
    fn from(observed: Option<usize>) -> Self {
        match observed {
            None => Self::Unknown,
            Some(0) => Self::Empty,
            Some(1..=255) => Self::Bytes1To255,
            Some(256..=4096) => Self::Bytes256To4096,
            Some(4097..=65536) => Self::Bytes4097To65536,
            Some(_) => Self::Over65536Bytes,
        }
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "view")]
pub(crate) enum View {
    ClientRequest,
    ClientResponse,
    UpstreamRequest { attempt: NonZeroU32 },
    UpstreamResponse { attempt: NonZeroU32 },
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Role {
    System,
    Developer,
    User,
    Assistant,
    Tool,
    Other,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EventClass {
    Start,
    Content,
    ToolStart,
    ToolEnd,
    ToolResult,
    Media,
    Usage,
    Done,
    Error,
    Cancelled,
    Other,
}

impl From<Kind> for EventClass {
    fn from(kind: Kind) -> Self {
        match kind {
            Kind::RequestStart | Kind::ResponseStart => Self::Start,
            Kind::BlockStart | Kind::BlockEnd => Self::Content,
            Kind::ToolStart => Self::ToolStart,
            Kind::ToolEnd => Self::ToolEnd,
            Kind::ToolResult => Self::ToolResult,
            Kind::MediaStart | Kind::MediaEnd | Kind::MediaTranscript => Self::Media,
            Kind::Usage | Kind::CountTokens => Self::Usage,
            Kind::Done => Self::Done,
            Kind::Error => Self::Error,
            Kind::Cancelled => Self::Cancelled,
            _ => Self::Other,
        }
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Omission {
    OpaqueText,
    PrivateReference,
    Media,
    Unsupported,
    Invalid,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub(crate) enum Usage {
    Unknown,
    Known { input_tokens: u64, output_tokens: u64 },
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    Completed,
    Failed,
    Denied,
    Cancelled,
    Limited,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "category")]
pub(crate) enum SelectedModel {
    Unavailable,
    Catalogue { ordinal: u32 },
    Uncatalogued { ordinal: u32 },
}
#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PhysicalSends {
    Unknown,
}
#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum OutboundModel {
    Absent,
    Unavailable,
    #[serde(untagged)]
    Same {
        ordinal: u32,
    },
}
#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Delivery {
    Eof,
    Error,
    Drop,
}
#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub(crate) enum Fact {
    GatewayAttempt {
        config_generation: u64,
        store_generation: u64,
        public_model: Option<u32>,
        selected_target: u32,
        selected_model: SelectedModel,
        physical_sends: PhysicalSends,
        outbound_model: OutboundModel,
    },
    AttemptResult {
        outcome: Outcome,
        #[serde(skip_serializing_if = "Option::is_none")]
        failure: Option<AttemptFailure>,
        reported_total: Option<u64>,
        charged: Option<u64>,
        live_revision: u64,
        saved_revision: u64,
    },
    CountNeutral {
        rejection: Rejection,
    },
    CallOffer,
    PinnedHangup,
    CallAnswer,
    HangupAccepted,
    ChatRequest {
        stream: bool,
    },
    Delivery {
        terminal: Delivery,
    },
    Head {
        headers: HeaderPresence,
        framing: Framing,
        length: LengthBucket,
        status: Option<HttpStatus>,
    },
    Item {
        role: Role,
        class: EventClass,
    },
    Event {
        class: EventClass,
    },
    Omitted {
        reason: Omission,
        length: LengthBucket,
    },
    Usage {
        usage: Usage,
    },
    Terminal {
        outcome: Outcome,
        elapsed_ms: u64,
    },
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) struct Record {
    #[serde(flatten)]
    pub(crate) view: View,
    #[serde(flatten)]
    pub(crate) fact: Fact,
}
