//! `/admin/v0/session/passkey`: the dashboard's sign-in with a passkey.
//!
//! No credential comes with these requests, so each is counted ([`Budget`]) and none tells
//! whether a passkey exists: the options name no user and no credential, and every answer that
//! is not accepted gets the same 401. The options come with a cookie, so that another browser
//! cannot finish the sign-in. A session opens only after the new signature counter is stored.
//!
//! [`Budget`]: crate::management::api::passkeys::ceremonies::Budget

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{FromRequest as _, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ck_config::Config;
use serde::Deserialize;
use utoipa::ToSchema;
use webauthn_rs::prelude::PublicKeyCredential;

use super::{BODY_LIMIT, PasskeyCeremony, at_the_origin, busy, not_accepted, read, refused, unsaved};
use crate::management::api::Management;
use crate::management::api::admin::extract::LimitedBody;
use crate::management::api::admin::{AdminError, blocking, send};
use crate::management::api::passkeys::RECORD_VERSION;
use crate::management::api::passkeys::ceremonies::{Ceremony, LIFETIME, Purpose};
use crate::management::api::passkeys::verifier::Verifier;
use crate::management::api::session::{cookie_values, digest, https, named_cookie, random_id};
use crate::management::api::v0::Errors;
use crate::management::api::v0::session::{
    Caller, SignIn, SignedIn, answer, caller, end, not_the_dashboard, signed_in,
};

/// Holds a random value that ties a sign-in to the browser that began it.
const BROWSER: &str = "cooker_passkey";

/// The browser's answer to the options of a sign-in.
#[derive(Deserialize, ToSchema)]
pub(crate) struct PasskeyAssertion {
    /// The `ceremony_id` that came with the options.
    ceremony_id: String,
    /// The `toJSON()` form of the credential that `navigator.credentials.get()` gave.
    #[schema(value_type = serde_json::Value)]
    credential: PublicKeyCredential,
}

/// What both requests of a sign-in pass before their body is read.
fn admitted(state: &Management, cfg: &Config, parts: &Parts, from: &Caller) -> Result<Verifier, AdminError> {
    if let Some(problem) = not_the_dashboard(cfg, parts, from) {
        return Err(refused(state, StatusCode::FORBIDDEN, problem));
    }
    (state.access.admit(cfg, &from.ip, from.local)).map_err(|(status, message)| refused(state, status, &message))?;
    let verifier = at_the_origin(state, cfg, parts, from)?;
    let counted = state.passkeys.budget.admit(&from.ip, Instant::now());
    counted.map_err(|left| busy(state, left))?;
    Ok(verifier)
}

/// The options of the session, whose body may be empty.
async fn options(state: &Arc<Management>, body: Body) -> Result<SignIn, AdminError> {
    let body = LimitedBody::<BODY_LIMIT>::from_request(Request::new(body), state).await?;
    if body.0.is_empty() {
        return Ok(SignIn::default());
    }
    body.json(state, None)
}

/// Start signing in with a passkey
///
/// Answers the options with which the browser uses a passkey, and a cookie that the answer has to
/// come back with. They are the same whether or not a passkey exists. Needs no key and no
/// session; only the page at `management.passkey-origin` may ask, and 404 `passkeys_disabled`
/// says that the setting is empty. An address may send 30 of these requests and of those that
/// finish a sign-in a minute, all addresses 300 together, and an address may have 8 attempts under
/// way. The management key signs in as before, whatever happens here. No precondition applies.
#[utoipa::path(
    post,
    path = "/admin/v0/session/passkey/options",
    operation_id = "startPasskeySignIn",
    tag = "session",
    // Named by reference, which leaves the body optional; `Option<SignIn>` would also allow `null`.
    request_body(
        content = ref("#/components/schemas/SignIn"),
        description = "The options of the session. An empty body leaves each at its default.",
    ),
    responses(
        (status = 200, description = "The options for the browser.", body = PasskeyCeremony, headers(
            ("X-Request-Id" = String, description = "Id of this request, also in the access log."),
            ("Set-Cookie" = String, description = "The cookie of this attempt, `cooker_passkey`, for 5 minutes."))),
        (status = 400, response = Errors),
        (status = 404, response = Errors),
        (status = 429, response = Errors),
    ),
    security(("dashboardHeader" = [])),
)]
pub(crate) async fn start_passkey_sign_in(State(state): State<Arc<Management>>, req: Request) -> Response {
    answer(start(&state, req).await.into_response())
}

async fn start(state: &Arc<Management>, req: Request) -> Result<Response, AdminError> {
    let (parts, body) = req.into_parts();
    let from = caller(state, &parts);
    let cfg = state.rt.config();
    let verifier = admitted(state, &cfg, &parts, &from)?;
    let Some((lifetime, path)) = options(state, body).await?.terms() else {
        return Err(AdminError::new(state, 400, "invalid_body", "invalid session request"));
    };
    // After the body, which may take its time: an attempt of an ended generation could only fail,
    // and would hold its place until then.
    let generation = state.access.sessions.generation();
    let (public_key, pending) = verifier.start_sign_in();
    // Another tab of the browser may wait with this cookie, which a new value would replace.
    let ceremonies = &state.passkeys.ceremonies;
    let held = cookie_values(&parts.headers, BROWSER)
        .into_iter()
        .find(|value| ceremonies.waits_for(&digest(value.as_bytes()), Instant::now()));
    let browser = held.map_or_else(random_id, str::to_owned);
    let cookie = named_cookie(BROWSER, &browser, &path, LIFETIME, https(&parts, from.trusted_proxy));
    let ceremony = Ceremony {
        origin: verifier.origin,
        purpose: Purpose::SignIn {
            browser: digest(browser.as_bytes()),
            generation,
            lifetime,
            path,
            state: pending,
        },
    };
    let begun = ceremonies.begin(&from.ip, ceremony, Instant::now());
    let ceremony_id = begun.map_err(|left| busy(state, left))?;
    let body = PasskeyCeremony {
        ceremony_id,
        public_key,
    };
    let mut response = send(state, StatusCode::OK, &body, None);
    response.headers_mut().insert(header::SET_COOKIE, cookie);
    Ok(response)
}

/// Sign in with a passkey
///
/// Checks the browser's answer and opens a session, as `POST /admin/v0/session` does: it sets the
/// cookie, answers the `dashboard_token`, and replaces the session whose cookie the request
/// carries. An attempt is spent by its first answer, right or wrong. 401 `passkey_refused` is the
/// one refusal, for an unknown passkey as for a wrong signature; it counts toward no ban, and the
/// management key signs in as before. After a 503 no session is open. No precondition applies.
#[utoipa::path(
    post,
    path = "/admin/v0/session/passkey/finish",
    operation_id = "finishPasskeySignIn",
    tag = "session",
    request_body(content = PasskeyAssertion, description = "The browser's answer, at most 32 KiB."),
    responses(
        (status = 200, description = "Signed in.", body = SignedIn, headers(
            ("X-Request-Id" = String, description = "Id of this request, also in the access log."),
            ("Set-Cookie" = String, description = "The session cookie, `cooker_session`. `cooker_passkey` is cleared \
                unless another sign-in of the browser waits."),
        )),
        (status = 400, response = Errors),
        (status = 401, response = Errors),
        (status = 404, response = Errors),
        (status = 429, response = Errors),
    ),
    security(("dashboardHeader" = [])),
)]
pub(crate) async fn finish_passkey_sign_in(State(state): State<Arc<Management>>, req: Request) -> Response {
    answer(finish(&state, req).await.into_response())
}

fn begun_here(headers: &HeaderMap, browser: &[u8; 32]) -> bool {
    let sent = cookie_values(headers, BROWSER);
    sent.iter().any(|value| digest(value.as_bytes()) == *browser)
}

async fn finish(state: &Arc<Management>, req: Request) -> Result<Response, AdminError> {
    let (parts, body) = req.into_parts();
    let from = caller(state, &parts);
    let cfg = state.rt.config();
    let verifier = admitted(state, &cfg, &parts, &from)?;
    let sent: PasskeyAssertion = read(state, body).await?;
    let Some(Ceremony {
        origin,
        purpose:
            Purpose::SignIn {
                browser,
                generation,
                lifetime,
                path,
                state: pending,
            },
    }) = state.passkeys.ceremonies.take(&sent.ceremony_id, Instant::now())
    else {
        return Err(not_accepted(state));
    };
    if origin != verifier.origin || !begun_here(&parts.headers, &browser) {
        return Err(not_accepted(state));
    }
    blocking(state.clone(), move |state| {
        let (user, credential_id) = verifier.claimed(&sent.credential).ok_or_else(|| not_accepted(state))?;
        let held = state.config.passkeys().into_iter().find(|held| {
            held.rp_id == verifier.rp_id
                && held.record_version == RECORD_VERSION
                && held.credential_id == credential_id
                && held.user_handle == user.as_bytes()
        });
        let held = held.ok_or_else(|| not_accepted(state))?;
        let record = verifier.finish_sign_in(&sent.credential, pending, &held.record);
        let record = record.ok_or_else(|| not_accepted(state))?;
        // Refused for a counter that another answer has used, and for a passkey deleted meanwhile.
        let stored = state.config.update_passkey(&held.id, held.rev, RECORD_VERSION, record);
        stored.map_err(|e| {
            if e.status < 500 {
                not_accepted(state)
            } else {
                unsaved(state, &e)
            }
        })?;
        Ok(())
    })
    .await?;
    let sessions = &state.access.sessions;
    let opened = sessions.issue_since(generation, lifetime, path.clone(), Instant::now());
    let opened = opened.ok_or_else(|| not_accepted(state))?;
    end(state, &parts);
    let mut response = signed_in(state, &parts, &from, opened, lifetime, &path);
    if !state.passkeys.ceremonies.waits_for(&browser, Instant::now()) {
        let secure = https(&parts, from.trusted_proxy);
        let spent = named_cookie(BROWSER, "", &path, Duration::ZERO, secure);
        response.headers_mut().append(header::SET_COOKIE, spent);
    }
    Ok(response)
}
