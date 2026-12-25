//! `/admin/v0/sign-ins/callback`: the provider's answer from a browser that has no
//! management key.
//!
//! The `state` in it is all that admits it. It reaches only the pending sign-in of that state,
//! once. A state that was never issued, and one whose sign-in was cancelled, has ended or has
//! its answer, get the same 404 and change nothing. An address may send
//! [`MAX_CALLBACKS`] of them in [`WINDOW`].

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, FromRequestParts, RawQuery, State};
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use serde::Deserialize;
use utoipa::ToSchema;

use super::Errors;
use super::sign_ins::CallbackReceipt;
use crate::management::api::Management;
use crate::management::api::admin::extract::LimitedBody;
use crate::management::api::admin::{AdminError, error, send};
use crate::management::api::auth_files::Query;
use crate::management::api::oauth::{self, CallbackRequest};

/// A callback is a state, a code and an address.
const BODY_LIMIT: usize = 64 * 1024;
const MAX_CALLBACKS: u32 = 30;
const WINDOW: Duration = Duration::from_secs(60);

/// The callbacks without a key by client address, in the window since the instant. A new
/// window forgets every address, so the map holds the callers of one window only.
#[derive(Default)]
pub(crate) struct CallbackLimit(Mutex<Option<(Instant, HashMap<String, u32>)>>);

impl CallbackLimit {
    /// Counts one callback of `ip` at `now`. Where it is one too many, how long the window
    /// still lasts.
    pub(super) fn admit(&self, ip: &str, now: Instant) -> Result<(), Duration> {
        let mut window = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (since, callers) = match &mut *window {
            Some(window) if now.duration_since(window.0) < WINDOW => window,
            window => window.insert((now, HashMap::new())),
        };
        let sent = callers.entry(ip.to_owned()).or_default();
        if *sent == MAX_CALLBACKS {
            return Err(WINDOW - now.duration_since(*since));
        }
        *sent += 1;
        Ok(())
    }
}

/// The client address is within its limit; taken before the body is read.
pub(super) struct Admitted;

impl FromRequestParts<Arc<Management>> for Admitted {
    type Rejection = AdminError;

    async fn from_request_parts(parts: &mut Parts, state: &Arc<Management>) -> Result<Self, AdminError> {
        let peer = parts.extensions.get::<ConnectInfo<SocketAddr>>().map(|peer| peer.0);
        let ip = state.access.client_ip(peer, &parts.headers);
        state.callback_limit.admit(&ip, Instant::now()).map_err(|left| {
            let detail = "too many sign-in callbacks from this address; wait a minute";
            let mut refused = error(state, 429, "rate_limited", detail);
            let seconds = HeaderValue::from(left.as_secs() + 1);
            refused.headers_mut().insert(header::RETRY_AFTER, seconds);
            AdminError(Box::new(refused))
        })?;
        Ok(Self)
    }
}

/// A provider's answer.
#[derive(Deserialize, ToSchema)]
pub(super) struct SignInCallback {
    /// The `state` of the sign-in's address. Required here or in `redirect_url`.
    state: Option<String>,
    /// The code the provider issued.
    code: Option<String>,
    /// Why the provider refused; required without a code.
    error: Option<String>,
    /// The client id that Sign in with ChatGPT issued.
    client_id: Option<String>,
    /// The provider, which then has to be the one of the sign-in.
    provider: Option<String>,
    /// The whole address the browser ended on, for what the other fields leave out. Where it
    /// differs from one of them, no sign-in waits for the callback.
    redirect_url: Option<String>,
}

/// The one answer to a callback that no sign-in takes.
pub(super) fn waits_for_none(state: &Management) -> AdminError {
    AdminError::new(state, 404, "not_found", "no sign-in waits for this callback")
}

/// Answers a callback; the reason of a 404 is not told.
fn answer(state: &Arc<Management>, req: &CallbackRequest, query: Option<&Query>) -> Result<Response, AdminError> {
    oauth::accept(state, req, query).map_err(|refused| match refused {
        oauth::Refused::Invalid(detail) => AdminError::new(state, 400, "invalid_callback", detail),
        oauth::Refused::Unknown | oauth::Refused::Ended(_) => waits_for_none(state),
    })?;
    Ok(send(state, StatusCode::OK, &CallbackReceipt { status: "ok" }, None))
}

/// Return from the provider
///
/// Where a provider sends the browser back to. Needs no key: `state` names the pending
/// sign-in, which takes one callback. Parameters that are not listed are ignored, as a
/// provider adds its own. An address may send 30 callbacks a minute.
#[utoipa::path(
    get,
    path = "/admin/v0/sign-ins/callback",
    operation_id = "receiveSignInCallback",
    tag = "sign-ins",
    params(
        ("state" = String, Query, description = "The `state` of the sign-in's address."),
        ("code" = Option<String>, Query, description = "The code the provider issued."),
        ("error" = Option<String>, Query, description = "Why the provider refused; required without a code."),
        ("error_description" = Option<String>, Query, description = "Stands in for an empty `error`."),
        ("client_id" = Option<String>, Query, description = "The client id that Sign in with ChatGPT issued."),
        ("provider" = Option<String>, Query, description = "The provider, which then has to be the sign-in's."),
    ),
    responses(
        (status = 200, description = "The sign-in has the answer.", body = CallbackReceipt, headers(
            ("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 400, response = Errors),
        (status = 403, response = Errors),
        (status = 404, response = Errors),
        (status = 429, response = Errors),
    ),
    security(()),
)]
pub(super) async fn receive_sign_in_callback(
    State(state): State<Arc<Management>>,
    _: Admitted,
    RawQuery(raw): RawQuery,
) -> Result<Response, AdminError> {
    let query = Query::parse(raw);
    let first = |key: &str| query.first(key).trim().to_owned();
    let req = CallbackRequest {
        provider: first("provider"),
        code: first("code"),
        state: first("state"),
        error: Some(first("error"))
            .filter(|error| !error.is_empty())
            .unwrap_or_else(|| first("error_description")),
        client_id: first("client_id"),
        redirect_url: String::new(),
    };
    answer(&state, &req, Some(&query))
}

/// Send a provider's answer
///
/// The same as the `GET`, for a page that forwards what the provider sent it. Needs no key.
/// The body may have 64 KiB.
#[utoipa::path(
    post,
    path = "/admin/v0/sign-ins/callback",
    operation_id = "postSignInCallback",
    tag = "sign-ins",
    request_body(content = SignInCallback, description = "The answer."),
    responses(
        (status = 200, description = "The sign-in has the answer.", body = CallbackReceipt, headers(
            ("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 400, response = Errors),
        (status = 403, response = Errors),
        (status = 404, response = Errors),
        (status = 429, response = Errors),
    ),
    security(()),
)]
pub(super) async fn post_sign_in_callback(
    State(state): State<Arc<Management>>,
    _: Admitted,
    body: LimitedBody<BODY_LIMIT>,
) -> Result<Response, AdminError> {
    let sent: SignInCallback = body.json(&state, None)?;
    let req = CallbackRequest {
        provider: sent.provider.unwrap_or_default(),
        redirect_url: sent.redirect_url.unwrap_or_default(),
        code: sent.code.unwrap_or_default(),
        state: sent.state.unwrap_or_default(),
        error: sent.error.unwrap_or_default(),
        client_id: sent.client_id.unwrap_or_default(),
    };
    answer(&state, &req, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_is_held_to_its_limit_until_the_window_ends() {
        let (limit, start) = (CallbackLimit::default(), Instant::now());
        for _ in 0..MAX_CALLBACKS {
            assert_eq!(limit.admit("192.0.2.1", start), Ok(()));
        }
        let later = start + WINDOW / 4;
        assert_eq!(limit.admit("192.0.2.1", later), Err(WINDOW * 3 / 4));
        assert_eq!(limit.admit("192.0.2.2", later), Ok(()));
        assert_eq!(limit.admit("192.0.2.1", start + WINDOW), Ok(()));
        let held = limit.0.lock().unwrap();
        assert_eq!(
            held.as_ref().unwrap().1.len(),
            1,
            "a new window forgets the old callers"
        );
    }
}
