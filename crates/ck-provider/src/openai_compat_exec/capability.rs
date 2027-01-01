//! Capabilities and response ingress of a relay.

use super::*;

/// Chat generation, its token count, the Responses native compact, and image generation and
/// edits (`openai_compat_media`).
pub struct RelayCapability;

impl Capability for RelayCapability {
    fn destination(&self) -> &'static str {
        DESTINATION
    }

    fn admits(&self, operation: Operation) -> bool {
        operation.is_text() || matches!(operation, Operation::Media(Media::ImageGenerate | Media::ImageEdit))
    }

    fn validate(&self, view: RequestView<'_>) -> codec::Result<()> {
        match view.operation {
            Operation::Generate => ChatCapability.validate(view),
            // A count is valid exactly when the generation it projects is.
            Operation::CountTokens => ChatCapability.validate(RequestView {
                operation: Operation::Generate,
                ..view
            }),
            Operation::Compact => ResponsesCapability.validate(view),
            Operation::Media(Media::ImageGenerate) => {
                crate::media_exec::check_images(view, crate::codec::images::Destination::OpenAi)
            }
            Operation::Media(Media::ImageEdit) => crate::media_exec::check_images(
                view,
                crate::openai_compat_media::edit_destination(view.document, crate::openai_compat_media::CHECK_BOUNDARY),
            ),
            Operation::Media(_) | Operation::AlphaSearch => Err(codec::Error::Unsupported),
        }
    }
}

/// Model-specific relay semantics, selected before any attempt sends bytes.
pub struct ModelCapability {
    glm: bool,
}

impl ModelCapability {
    pub(super) fn new(attempt: &Attempt<'_>) -> Self {
        let (model, _) = thinking::split_suffix(attempt.model);
        Self {
            glm: thinking::glm::is_model(model),
        }
    }
}

impl Capability for ModelCapability {
    fn destination(&self) -> &'static str {
        if self.glm { "glm-chat" } else { DESTINATION }
    }

    fn admits(&self, operation: Operation) -> bool {
        if self.glm {
            operation.is_text()
        } else {
            RelayCapability.admits(operation)
        }
    }

    fn validate(&self, view: RequestView<'_>) -> codec::Result<()> {
        if view.operation == Operation::Generate
            && source(view.document)? == Format::OpenAIResponse
            && compaction::summary_operation(view.document)?.is_none()
        {
            return crate::codec::responses::request::validate::validate(view, self.destination());
        }
        self.validate_chat(view)
    }
}

impl ModelCapability {
    pub(super) fn validate_chat(&self, view: RequestView<'_>) -> codec::Result<()> {
        if self.glm {
            crate::codec::chat::request::GlmCapability.validate(view)
        } else {
            RelayCapability.validate(view)
        }
    }
}

/// The response decoder of the upstream protocol the operation used. Boxed: the producer
/// task moves it once, and the variants differ in size.
pub enum RelayIngress {
    Chat(Box<ChatIngress>),
    Responses(Box<ResponsesIngress>),
    NativeStream(Box<ResponsesIngress>),
    Anthropic(Box<crate::claude::ClaudeIngress>),
    Media(crate::media_exec::MediaIngress),
}

impl codec::ResponseIngress for RelayIngress {
    fn accepted_native_stream(&self) -> Option<codec::AcceptedNativeStream> {
        matches!(self, Self::NativeStream(_)).then_some(codec::AcceptedNativeStream(()))
    }
    fn explicit_protocol_error(&self) -> Option<codec::ExplicitProtocolError> {
        match self {
            Self::NativeStream(ingress) => ingress.explicit_protocol_error(),
            _ => None,
        }
    }
    fn flush_deadline(&self) -> Option<std::time::Instant> {
        match self {
            Self::Chat(ingress) => ingress.flush_deadline(),
            Self::Responses(ingress) | Self::NativeStream(ingress) => ingress.flush_deadline(),
            Self::Anthropic(ingress) => ingress.flush_deadline(),
            Self::Media(ingress) => ingress.flush_deadline(),
        }
    }

    fn flush(&mut self, owner: &mut Writer) -> codec::Result<()> {
        match self {
            Self::Chat(ingress) => ingress.flush(owner),
            Self::Responses(ingress) | Self::NativeStream(ingress) => ingress.flush(owner),
            Self::Anthropic(ingress) => ingress.flush(owner),
            Self::Media(ingress) => ingress.flush(owner),
        }
    }

    fn advance(&mut self, owner: &mut Writer, bytes: &[u8]) -> codec::Result<()> {
        match self {
            Self::Chat(ingress) => ingress.advance(owner, bytes),
            Self::Responses(ingress) | Self::NativeStream(ingress) => ingress.advance(owner, bytes),
            Self::Anthropic(ingress) => ingress.advance(owner, bytes),
            Self::Media(ingress) => ingress.advance(owner, bytes),
        }
    }

    fn finish(&mut self, owner: &mut Writer) -> codec::Result<()> {
        match self {
            Self::Chat(ingress) => ingress.finish(owner),
            Self::Responses(ingress) | Self::NativeStream(ingress) => ingress.finish(owner),
            Self::Anthropic(ingress) => ingress.finish(owner),
            Self::Media(ingress) => ingress.finish(owner),
        }
    }

    fn fail(&mut self, owner: &mut Writer, status: u16, scope: &'static str) -> codec::Result<()> {
        match self {
            Self::Chat(ingress) => ingress.fail(owner, status, scope),
            Self::Responses(ingress) | Self::NativeStream(ingress) => ingress.fail(owner, status, scope),
            Self::Anthropic(ingress) => ingress.fail(owner, status, scope),
            Self::Media(ingress) => ingress.fail(owner, status, scope),
        }
    }
}
