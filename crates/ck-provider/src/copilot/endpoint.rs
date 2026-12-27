//! The account supplies endpoint names, never a request URL.

use crate::format::Format;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Endpoint {
    Chat,
    Responses,
    Messages,
}

impl Endpoint {
    pub(super) fn path(self) -> &'static str {
        match self {
            Self::Chat => "/chat/completions",
            Self::Responses => "/responses",
            Self::Messages => "/v1/messages",
        }
    }

    pub(super) fn format(self) -> Format {
        match self {
            Self::Chat => Format::OpenAI,
            Self::Responses => Format::OpenAIResponse,
            Self::Messages => Format::Claude,
        }
    }

    /// Prefer a native request, then Responses, then Chat, regardless of listing order.
    pub(super) fn choose<'a>(paths: impl Iterator<Item = &'a str> + Clone, source: &str) -> Option<Self> {
        [Self::Responses, Self::Chat, Self::Messages]
            .into_iter()
            .filter(|endpoint| paths.clone().any(|path| path == endpoint.path()))
            .min_by_key(|endpoint| endpoint.format().as_str() != source)
    }
}

#[test]
fn copilot_prefers_chat_over_non_native_messages() {
    let paths = ["/v1/messages", "/chat/completions"];
    assert_eq!(Endpoint::choose(paths.into_iter(), "gemini"), Some(Endpoint::Chat));
}
