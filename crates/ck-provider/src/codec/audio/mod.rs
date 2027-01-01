//! Bounded speech and transcription requests and their finite responses.
//!
//! Request documents use `model`, `text` and `x_ck.provider_parameters.audio`;
//! unknown wire members remain provenance. Like the search document codec, request
//! decoding/encoding owns no transport or execution fence. The boundary must admit
//! the complete encoded request before sending it. Live audio and SSE speech are
//! unsupported. Response `finish` means successful, complete HTTP entity framing;
//! a body read failure must call `fail`, even without a declared content length.

pub mod request;
pub mod response;

pub use request::{Decoder, Destination, check, encode};
pub use response::Ingress;

/// Response formats on the transcription route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TranscriptionFormat {
    Json,
    Text,
    VerboseJson,
}

impl TranscriptionFormat {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "json" => Some(Self::Json),
            "text" => Some(Self::Text),
            "verbose_json" => Some(Self::VerboseJson),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Text => "text",
            Self::VerboseJson => "verbose_json",
        }
    }
}
