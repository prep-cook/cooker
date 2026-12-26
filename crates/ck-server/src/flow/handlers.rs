//! The HTTP handlers of the inference routes.

use super::*;

/// `POST /v1/chat/completions`.
pub(crate) async fn chat_completions(
    State(rt): State<Arc<Runtime>>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
    limit: Limit,
    mut req: axum::extract::Request,
) -> Response {
    use crate::observability::{api::CHAT_OBSERVATION, capture::dispatcher::Snapshot};
    let observation = req
        .extensions_mut()
        .remove::<Snapshot>()
        .and_then(|snapshot| rt.observation.get()?.admit(snapshot));
    let mut response = CHAT_OBSERVATION
        .scope(
            observation.clone(),
            handle(Protocol::Chat, None, rt, caller, headers, limit, req),
        )
        .await;
    if let Some(obs) = observation {
        response.extensions_mut().insert(obs);
    }
    response
}

/// Baseline speech aliases share admission and delivery; keep their actual route in telemetry.
pub(crate) async fn speech(
    State(rt): State<Arc<Runtime>>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
    limit: Limit,
    req: axum::extract::Request,
) -> Response {
    let protocol = Protocol::Speech {
        tts: req.uri().path() == "/v1/tts",
    };
    handle(protocol, None, rt, caller, headers, limit, req).await
}

/// `POST /v1/images/generations` uses shared admission and media delivery.
pub(crate) async fn images(
    State(rt): State<Arc<Runtime>>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
    limit: Limit,
    req: axum::extract::Request,
) -> Response {
    let protocol = Protocol::Image {
        mode: if req.uri().path() == "/v1/images/edits" {
            ck_translate::images::Mode::Edit
        } else {
            ck_translate::images::Mode::Generate
        },
        stream: false,
        delivery: ck_translate::images::Delivery::Base64,
    };
    handle(protocol, None, rt, caller, headers, limit, req).await
}

pub(crate) async fn video_create(
    State(rt): State<Arc<Runtime>>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
    limit: Limit,
    req: axum::extract::Request,
) -> Response {
    let route = match req.uri().path() {
        "/openai/v1/videos" => VideoRoute::OpenAiCreate,
        "/v1/videos/generations" => VideoRoute::NativeGeneration,
        "/v1/videos/edits" => VideoRoute::NativeEdit,
        "/v1/videos/extensions" => VideoRoute::NativeExtend,
        _ => VideoRoute::NativeCreate,
    };
    handle(Protocol::Video(route), None, rt, caller, headers, limit, req).await
}

pub(crate) async fn video_poll(
    State(rt): State<Arc<Runtime>>,
    Extension(caller): Extension<Caller>,
    matched: axum::extract::MatchedPath,
    Path(id): Path<String>,
    headers: HeaderMap,
    limit: Limit,
    req: axum::extract::Request,
) -> Response {
    let route = match matched.as_str() {
        "/openai/v1/videos/{video_id}/content" => VideoRoute::Content,
        "/openai/v1/videos/{video_id}" => VideoRoute::OpenAiPoll,
        _ => VideoRoute::NativePoll,
    };
    handle(Protocol::Video(route), Some(id), rt, caller, headers, limit, req).await
}

pub(crate) async fn deferred_chat_poll(
    State(rt): State<Arc<Runtime>>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
    headers: HeaderMap,
    limit: Limit,
    req: axum::extract::Request,
) -> Response {
    handle(Protocol::DeferredPoll, Some(id), rt, caller, headers, limit, req).await
}

pub(crate) async fn responses_compact(
    State(rt): State<Arc<Runtime>>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
    limit: Limit,
    req: axum::extract::Request,
) -> Response {
    let codex = req.uri().path() == "/backend-api/codex/responses/compact";
    handle(
        Protocol::ResponsesCompact { codex },
        None,
        rt,
        caller,
        headers,
        limit,
        req,
    )
    .await
}

pub(crate) async fn responses_input_tokens(
    State(rt): State<Arc<Runtime>>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
    limit: Limit,
    req: axum::extract::Request,
) -> Response {
    handle(Protocol::ResponsesCount, None, rt, caller, headers, limit, req).await
}
