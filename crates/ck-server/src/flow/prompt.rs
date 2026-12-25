//! Stored prompts without a `model`.

use super::*;

/// Stored prompts own their model; only the native OpenAI/Codex provider resolves them.
pub(super) fn owns_model(call: &Call) -> bool {
    let has = |name: &str| ck_provider::json::get(&call.body, name).exists();
    call.protocol.format() == Format::OpenAIResponse && call.model.is_empty() && !has("model") && has("prompt")
}

pub(super) fn route() -> RouteMatch {
    RouteMatch {
        providers: vec!["codex".into()],
        ..RouteMatch::default()
    }
}

pub(super) fn no_resolver() -> Failure {
    Failure::Exec(ExecError::local(
        400,
        FailureScope::Request,
        "model is required when no native prompt resolver is available",
    ))
}
