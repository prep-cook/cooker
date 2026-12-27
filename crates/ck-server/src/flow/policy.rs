//! What a client key is held to beyond its count: the models a request names, and its places.

use ck_data_control::{Full, allowed};
use ck_provider::json;

use super::*;
use crate::net::access;

/// The `Retry-After` of a refusal, for the error event of a socket, which has no HTTP headers.
#[derive(Clone, Default)]
pub(super) struct RetryAfter(pub(super) HeaderMap);

/// The refusal of a request whose key has no free place.
pub(super) fn full(protocol: Protocol, full: Full) -> Response {
    let (message, seconds) = access::full(full);
    let mut response = refusal(protocol, 429, message);
    if let Some(seconds) = seconds {
        let retry = HeaderMap::from_iter([(header::RETRY_AFTER, HeaderValue::from(seconds))]);
        response.headers_mut().extend(retry.clone());
        response.extensions_mut().insert(RetryAfter(retry));
    }
    response
}

/// The refusal of the first model that `call` names and its key may not use. `asked` is the name
/// the client wrote where the route reads it as another one.
pub(super) fn refused_model(call: &Call, asked: Option<&str>, models: Option<&[String]>) -> Option<Response> {
    models?;
    let asked = asked.unwrap_or(&call.model);
    let refused = if !allowed(models, asked) && (!asked.is_empty() || upstream_chooses(call)) {
        if asked.is_empty() {
            "chosen by the upstream".to_owned()
        } else {
            asked.to_owned()
        }
    } else {
        further_models(call).into_iter().find(|model| !allowed(models, model))?
    };
    Some(refusal(call.protocol, 403, access::model_refusal(&refused)))
}

/// Whether a request without a model is still served. Every other one is refused later as one
/// that names no known model.
fn upstream_chooses(call: &Call) -> bool {
    prompt::owns_model(call) || matches!(call.protocol, Protocol::Search { .. })
}

/// The models a request names besides its own: those of its tools, and those that a Messages
/// request falls back to.
fn further_models(call: &Call) -> Vec<String> {
    let mut models = Vec::new();
    match call.protocol {
        Protocol::Chat | Protocol::DeferredCreate => {}
        Protocol::Anthropic | Protocol::AnthropicCount => {
            named(&json::get(&call.body, "fallbacks"), &mut models);
        }
        Protocol::Responses { .. } | Protocol::ResponsesCompact { .. } | Protocol::ResponsesCount => {
            for item in json::get(&call.body, "input").array() {
                named(&item.get("tools"), &mut models);
            }
        }
        _ => return models,
    }
    named(&json::get(&call.body, "tools"), &mut models);
    models
}

/// The `model` of each entry of `list` that has one.
fn named(list: &json::Res<'_>, models: &mut Vec<String>) {
    for entry in list.array() {
        let model = entry.get("model");
        if model.kind == json::Kind::String {
            models.push(model.str().into_owned());
        }
    }
}

fn refusal(protocol: Protocol, status: u16, message: impl Into<String>) -> Response {
    protocol.failure(&Failure::Exec(ExecError::local(status, FailureScope::Request, message)))
}
