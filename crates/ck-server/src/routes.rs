//! The served HTTP surface: the route table and the answers to a method a path does not take.

use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, MatchedPath, OriginalUri, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Router, middleware};

use crate::http::errors::ANTHROPIC_MAX_REQUEST_BYTES;
use crate::http::respond;
use crate::inference::models;
use crate::management::api::{self as admin, Management};
use crate::net::access;
use crate::{MAX_REQUEST_BYTES, Runtime, flow, runtime};
use ck_config::gostr::trim_space;

/// The API routes alone.
pub fn router(rt: Arc<Runtime>) -> Router {
    let auth = || middleware::from_fn_with_state(rt.clone(), access::require_client_key);
    let v1 = Router::new()
        .route("/v1/models", get(models::unified))
        .route("/v1/models/", get(models::detail))
        .route("/v1/models/{*model}", get(models::detail))
        .route("/v1beta/models", get(models::gemini_list))
        .route("/v1/images/generations", post(flow::images))
        .route("/v1/images/edits", post(flow::images))
        .route("/v1/images/{request_id}", get(crate::inference::images::retrieve))
        .route("/v1/videos", post(flow::video_create))
        .route("/v1/videos/generations", post(flow::video_create))
        .route("/v1/videos/edits", post(flow::video_create))
        .route("/v1/videos/extensions", post(flow::video_create))
        // The polls of both video APIs: a job answers in the form of the one that created it.
        .route("/v1/videos/{video_id}", get(flow::video_poll))
        .route("/v1/videos/{video_id}/content", get(flow::video_poll))
        .route("/v1/audio/speech", post(flow::speech))
        .route("/v1/tts", post(flow::speech))
        .route("/v1/audio/transcriptions", post(flow::speech))
        .route("/v1/chat/completions", post(flow::chat_completions))
        // xAI deferred Chat poll.
        .route(
            "/v1/chat/deferred-completion/{request_id}",
            get(flow::deferred_chat_poll),
        )
        .route(
            "/v1/messages",
            post(crate::inference::claude::messages).layer(DefaultBodyLimit::max(ANTHROPIC_MAX_REQUEST_BYTES)),
        )
        .route(
            "/v1/messages/count_tokens",
            post(crate::inference::claude::count_tokens).layer(DefaultBodyLimit::max(ANTHROPIC_MAX_REQUEST_BYTES)),
        )
        .route("/v1beta/interactions", post(crate::inference::gemini::interactions))
        .route(
            "/v1beta/models/{*action}",
            post(crate::inference::gemini::action).get(models::gemini_get),
        )
        .route("/v1/streams", get(flow::resume::get))
        .route(
            "/v1/responses",
            post(crate::inference::responses_state::create).get(flow::websocket::upgrade),
        )
        .route(
            crate::inference::responses_state::CODEX_PATH,
            post(crate::inference::responses_state::create).get(flow::websocket::upgrade),
        )
        .route("/v1/responses/compact", post(flow::responses_compact))
        .route("/v1/responses/input_tokens", post(flow::responses_input_tokens))
        .route("/backend-api/codex/responses/compact", post(flow::responses_compact))
        .route(
            "/v1/responses/{id}",
            get(crate::inference::responses_state::retrieve).delete(crate::inference::responses_state::delete),
        )
        .route(
            "/v1/responses/{id}/cancel",
            post(crate::inference::responses_state::cancel),
        )
        .route("/v1/completions", post(crate::inference::openai::completions))
        .merge(crate::inference::codex_alpha::routes())
        .route_layer(auth());
    Router::new()
        .merge(unguarded())
        .merge(crate::aistudio_relay::routes(&rt))
        .merge(crate::realtime::api::routes(&rt))
        .merge(crate::net::key_usage::routes())
        .merge(v1)
        // Matched API routes only: management answers its own HEADs.
        .route_layer(middleware::from_fn(matched))
        .method_not_allowed_fallback(wrong_method)
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
        .with_state(rt)
}

/// The API routes and `management`, which also answers the paths that have no route.
pub(crate) fn app(rt: Arc<Runtime>, management: Router) -> Router {
    router(rt).fallback_service(management)
}

/// The whole HTTP service: the API, the dashboard and management routes as its fallback,
/// and the layers around both. The binary, the benchmark and whole-service tests serve it.
pub fn http_service(rt: &Arc<Runtime>, management: Arc<Management>) -> Router {
    let service = app(rt.clone(), admin::router(management.clone()));
    let service = service.layer(middleware::from_fn(admin::cors));
    let service = admin::keyless_guard(rt, service);
    let service = crate::http::body_limit::layer(rt, service);
    let service = crate::observability::error_log::router(&management, service);
    let service = crate::observability::api::router(rt, service);
    let service = service.layer(middleware::from_fn(crate::http::early_close::advertise));
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    let service = crate::net::heap_trim::layer(service);
    service
}

/// Marks a route that answers without an authorization check, with the reason. A route has
/// either this or a guard; `authz_tests` fails on one with neither and on one with both. The
/// mark exists in tests only: here the layer changes nothing.
#[cfg(not(test))]
pub(crate) fn public(_reason: &'static str) -> tower::layer::util::Identity {
    tower::layer::util::Identity::new()
}

#[cfg(test)]
pub(crate) use authz_tests::public;

/// Why a provider's sign-in redirect is [`public`].
pub(crate) const REDIRECT: &str =
    "a browser returning from the provider has no key; the code reaches only the pending sign-in its state names";

/// The API routes outside every guard.
fn unguarded() -> Router<Arc<Runtime>> {
    let health = public("liveness probe; tells only that the process serves");
    Router::new()
        .route("/healthz", get(healthz).route_layer(health))
        .route(
            "/",
            get(root).route_layer(public(
                "fixed text naming the API, or the dashboard's address; holds no data",
            )),
        )
        .route("/anthropic/callback", get(callback).route_layer(public(REDIRECT)))
        .route("/codex/callback", get(callback).route_layer(public(REDIRECT)))
        .route("/antigravity/callback", get(callback).route_layer(public(REDIRECT)))
        // Devin returns only to `/callback` (management `start_devin`).
        .route("/callback", get(devin_callback).route_layer(public(REDIRECT)))
}

/// These GETs can deliver a sign-in code, poll an upstream or open a socket. Axum would
/// dispatch HEAD to the GET handler and advertise it in every 405 for that path.
fn without_head(route: &str) -> Option<&'static str> {
    match route {
        "/v1/responses"
        | crate::inference::responses_state::CODEX_PATH
        | "/v1/realtime"
        | "/v1/realtime/translations" => Some("GET,POST"),
        "/v1/responses/{id}" => Some("GET,DELETE"),
        "/anthropic/callback"
        | "/codex/callback"
        | "/antigravity/callback"
        | "/callback"
        | "/v1/images/{request_id}"
        | "/v1/videos/{video_id}"
        | "/v1/videos/{video_id}/content"
        | "/v1/chat/deferred-completion/{request_id}"
        | "/v1/streams"
        | "/v1/live/{call_id}"
        | "/v1/realtime/calls/{call_id}"
        | ck_provider::wsrelay::PATH => Some("GET"),
        _ => None,
    }
}

/// The response carries the route's template to the error log, whose layer runs before routing.
async fn matched(route: MatchedPath, req: axum::extract::Request, next: middleware::Next) -> Response {
    let mut res = if req.method() == Method::HEAD && without_head(route.as_str()).is_some() {
        wrong_method(route.clone(), req).await
    } else {
        next.run(req).await
    };
    res.extensions_mut().insert(route);
    res
}

const WRONG_METHOD: &str = "This endpoint does not support the request's method.";

/// Axum supplies `Allow` unless the route opts out of implicit HEAD.
async fn wrong_method(route: MatchedPath, req: axum::extract::Request) -> Response {
    let mut response = crate::http::errors::local(&req, 405, WRONG_METHOD);
    if let Some(methods) = without_head(route.as_str()) {
        response
            .headers_mut()
            .insert(header::ALLOW, HeaderValue::from_static(methods));
    }
    response
}

async fn healthz() -> Response {
    respond::gin_json(200, r#"{"status":"ok"}"#.into())
}

/// A browser is sent to the dashboard; a program learns what it reached.
async fn root(State(rt): State<Arc<Runtime>>, headers: HeaderMap) -> Response {
    let page = headers
        .get_all(header::ACCEPT)
        .iter()
        .any(|accept| accept.to_str().is_ok_and(|accept| accept.contains("text/html")));
    if page && !rt.config().management.disable_control_panel {
        // Relative, so that it also holds behind a reverse proxy with a path of its own.
        let to = [(header::LOCATION, "management.html"), (header::VARY, "Accept")];
        return (StatusCode::FOUND, to).into_response();
    }
    let mut response = respond::gin_json(
        200,
        r#"{"endpoints":["POST /v1/chat/completions","POST /v1/completions","GET /v1/models"],"message":"cooker"}"#
            .into(),
    );
    response
        .headers_mut()
        .insert(header::VARY, HeaderValue::from_static("Accept"));
    response
}

/// The code is exchanged after this page is sent, so it cannot say whether the sign-in
/// succeeded.
const CALLBACK_HTML: &str = r#"<html><head><meta charset="utf-8"><title>Sign-in answer received</title><script>setTimeout(function(){window.close();},5000);</script></head><body><h1>Sign-in answer received</h1><p>Go back to the dashboard to see the result.</p><p>This window will close automatically in 5 seconds.</p></body></html>"#;

fn html() -> Response {
    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        )],
        CALLBACK_HTML,
    )
        .into_response()
}

/// `code`, `state` and `error` (else `error_description`) of an OAuth redirect. Go's
/// Devin handler trims each value before the fallback; the other handlers do not
/// (server_routes.go).
fn callback_query(query: &str, trim: bool) -> (String, String, String) {
    let get = |name| {
        let value = access::query_get(query, name)
            .map(|v| String::from_utf8_lossy(&v).into_owned())
            .unwrap_or_default();
        if trim {
            String::from_utf8_lossy(trim_space(value.as_bytes())).into_owned()
        } else {
            value
        }
    };
    let mut error = get("error");
    if error.is_empty() {
        error = get("error_description");
    }
    (get("code"), get("state"), error)
}

/// Provider OAuth redirects on the main port: the code is handed to a pending
/// management login if one exists; the browser always sees the same neutral page.
async fn callback(State(rt): State<Arc<Runtime>>, OriginalUri(uri): OriginalUri) -> Response {
    let provider = match uri.path() {
        "/anthropic/callback" => "claude",
        "/codex/callback" => "codex",
        _ => "antigravity",
    };
    let (code, state, error) = callback_query(uri.query().unwrap_or_default(), false);
    if !state.is_empty() {
        let delivery = rt.deliver_oauth_callback(&runtime::state::OAuthCallback {
            provider,
            state,
            code,
            error,
        });
        // Go v8.0.35 `ae3ee3be`: only the Codex route reports the refusal.
        if provider == "codex" && delivery == runtime::state::OAuthDelivery::RequiresV8 {
            return respond::gin_json(
                409,
                r#"{"error":"SIWC callbacks require /admin/v0/sign-ins/callback"}"#.into(),
            );
        }
    }
    html()
}

async fn devin_callback(State(rt): State<Arc<Runtime>>, OriginalUri(uri): OriginalUri) -> Response {
    let (code, state, error) = callback_query(uri.query().unwrap_or_default(), true);
    let no_store = |mut res: Response| {
        res.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        res
    };
    if code.is_empty() && error.is_empty() {
        return no_store(respond::gin_json(
            400,
            r#"{"error":"code or error is required"}"#.into(),
        ));
    }
    let delivered = rt.deliver_oauth_callback(&runtime::state::OAuthCallback {
        provider: "devin",
        state,
        code,
        error,
    });
    use runtime::state::OAuthDelivery::{Answered, Delivered};
    // A reload while the login exchanges the code shows the page again.
    if !matches!(delivered, Delivered | Answered) {
        return no_store(respond::gin_json(
            400,
            r#"{"error":"invalid or expired OAuth callback"}"#.into(),
        ));
    }
    no_store(html())
}

#[cfg(test)]
#[path = "authz_tests.rs"]
mod authz_tests;

#[cfg(test)]
#[path = "dashboard_tests.rs"]
mod dashboard_tests;
