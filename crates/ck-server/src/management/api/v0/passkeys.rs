//! `/admin/v0/passkeys`: the passkeys that open the dashboard, and [`sign_in`] with one.
//!
//! Adding or deleting one needs the management key again beside the session: a stolen cookie is
//! not enough to plant a way back in, nor to lock the owner's out. The guard takes a key in
//! place of a cookie, so these operations check both themselves.

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{FromRequest as _, FromRequestParts as _, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::MethodRouter;
use ck_config::Config;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use utoipa_axum::router::{OpenApiRouter, UtoipaMethodRouterExt};
use utoipa_axum::routes;
use webauthn_rs::prelude::{RegisterPublicKeyCredential, Uuid};

use super::session::{Caller, answer, caller};
use super::{Errors, Link, config_page, denied};
use crate::management::api::Management;
use crate::management::api::access::provided_key;
use crate::management::api::admin::extract::{self, AdminQuery, Conditions, LimitedBody};
use crate::management::api::admin::{
    AdminError, PASSKEY_EXISTS, PASSKEY_LIMIT, SENSITIVE, blocking, error, error_at, fail, send,
};
use crate::management::api::origin::unlisted_host;
use crate::management::api::passkeys::ceremonies::{Ceremony, Purpose};
use crate::management::api::passkeys::verifier::Verifier;
use crate::management::api::passkeys::{RECORD_VERSION, from_its_page};
use crate::management::api::session::{EXPIRED, cookie_ids, refusal};
use crate::store::config_store::{CommitError, MAX_PASSKEYS, NewPasskey, Passkey, Precondition};

mod sign_in;

/// The answer of an authenticator, whose attestation may hold a certificate chain.
const BODY_LIMIT: usize = 32 * 1024;
const LABEL_LIMIT: usize = 64;

const OTHER_ORIGIN: &str = "passkeys work only on the page at management.passkey-origin: open the dashboard at that \
address (behind a reverse proxy, server.trusted-proxies has to list the proxy)";

/// The operations: `guard` takes a key or a session, `own_check` leaves the credentials to the
/// handler, and `keyless` marks the sign-in, which has none yet.
pub(super) fn operations(
    guard: &impl Fn(MethodRouter<Arc<Management>>) -> MethodRouter<Arc<Management>>,
    own_check: &impl Fn(MethodRouter<Arc<Management>>) -> MethodRouter<Arc<Management>>,
    keyless: &impl Fn(MethodRouter<Arc<Management>>) -> MethodRouter<Arc<Management>>,
) -> OpenApiRouter<Arc<Management>> {
    OpenApiRouter::new()
        .routes(routes!(list_passkeys).map(guard))
        .routes(routes!(delete_passkey).map(own_check))
        .routes(routes!(start_passkey_enrolment).map(own_check))
        .routes(routes!(finish_passkey_enrolment).map(own_check))
        .routes(routes!(sign_in::start_passkey_sign_in).map(keyless))
        .routes(routes!(sign_in::finish_passkey_sign_in).map(keyless))
}

/// A passkey of the dashboard. The credential itself is not shown.
#[derive(Serialize, ToSchema)]
pub(super) struct DashboardPasskey {
    /// Id of the passkey here; not the id its authenticator knows it by.
    id: String,
    /// What the owner called it.
    label: String,
    /// The host name it was made for. It signs in at `management.passkey-origin` only while
    /// that has this host name.
    rp_id: String,
    /// When it was added, RFC 3339.
    created_at: String,
    /// Its revision, which a deletion names in `If-Match`. A sign-in does not change it.
    rev: u64,
}

impl From<Passkey> for DashboardPasskey {
    fn from(passkey: Passkey) -> Self {
        Self {
            id: passkey.id,
            label: passkey.label,
            rp_id: passkey.rp_id,
            created_at: passkey.created_at,
            rev: passkey.rev,
        }
    }
}

/// Passkeys, oldest first.
#[derive(Serialize, ToSchema)]
pub(super) struct DashboardPasskeys {
    /// The passkeys of this page.
    passkeys: Vec<DashboardPasskey>,
    /// `next`, when more follow.
    links: Vec<Link>,
}

/// What a browser needs to create or use a passkey.
#[derive(Serialize, ToSchema)]
pub(super) struct PasskeyCeremony {
    /// Names this attempt in the request that finishes it. Good for one answer within 5 minutes.
    ceremony_id: String,
    /// The options for the browser, in the JSON form of WebAuthn: the argument of
    /// `PublicKeyCredential.parseCreationOptionsFromJSON()` for a new passkey, and of
    /// `parseRequestOptionsFromJSON()` for a sign-in.
    public_key: serde_json::Value,
}

/// A passkey to add.
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct PasskeyEnrolment {
    /// A name to tell it from the others, such as the device's. From 1 to 64 characters.
    label: String,
}

/// The browser's answer to the options of a new passkey.
#[derive(Deserialize, ToSchema)]
pub(super) struct PasskeyCreation {
    /// The `ceremony_id` that came with the options.
    ceremony_id: String,
    /// The `toJSON()` form of the credential that `navigator.credentials.create()` gave.
    #[schema(value_type = serde_json::Value)]
    credential: RegisterPublicKeyCredential,
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(super) struct ListQuery {
    limit: Option<NonZeroU32>,
    marker: Option<String>,
}

/// A refused credential or request, 401 or 403.
fn refused(state: &Management, status: StatusCode, message: &str) -> AdminError {
    AdminError(Box::new(denied(state, status, message)))
}

/// The one answer to a ceremony that is unknown, over, spent, of another browser or not
/// verified. It does not say which, nor whether the passkey is known.
fn not_accepted(state: &Management) -> AdminError {
    AdminError::new(
        state,
        401,
        "passkey_refused",
        "the passkey was not accepted; start again",
    )
}

/// Too many requests or ceremonies, of which the next is possible after `left`.
fn busy(state: &Management, left: Duration) -> AdminError {
    let detail = "too many passkey requests; wait, or sign in with the management key";
    let mut refused = error(state, 429, "rate_limited", detail);
    let seconds = HeaderValue::from(left.as_secs() + 1);
    refused.headers_mut().insert(header::RETRY_AFTER, seconds);
    AdminError(Box::new(refused))
}

/// The refusal of the store. Where the write itself failed it may still take effect: the next
/// write of the store first completes one that reached its recovery copy.
fn unsaved(state: &Management, e: &CommitError) -> AdminError {
    if e.status < 500 {
        return fail(state, e);
    }
    tracing::error!(code = e.code, "a passkey could not be stored");
    let detail = "the store could not confirm the change, which may still appear later";
    AdminError::new(state, 503, "store_failed", detail)
}

/// Deletes a passkey, and with it every session and every ceremony, because one of them may have
/// come from it.
fn remove(state: &Management, id: &str, rev: u64) -> Result<(), AdminError> {
    let deleted = state.config.delete_passkey(id, rev);
    // After the deletion, so that a sign-in under way finds either no passkey or no session. A
    // write that failed may still take effect.
    if deleted.as_ref().err().is_none_or(|e| e.status >= 500) {
        state.access.sessions.end_all();
        state.passkeys.ceremonies.end_all();
    }
    deleted.map_err(|e| unsaved(state, &e))
}

/// 403 unless the dashboard's own script sent the request to a host name that management
/// answers to.
fn from_the_dashboard(state: &Management, cfg: &Config, parts: &Parts, from: &Caller) -> Result<(), AdminError> {
    let problem = unlisted_host(cfg, &parts.headers, &parts.uri, from.trusted_proxy)
        .or_else(|| refusal(&parts.headers, &parts.uri, from.trusted_proxy));
    match problem {
        Some(problem) => Err(refused(state, StatusCode::FORBIDDEN, problem)),
        None => Ok(()),
    }
}

/// The verifier of the passkey origin: 404 while passkeys are off, 403 when the request did not
/// come from that origin to itself.
fn at_the_origin(state: &Management, cfg: &Config, parts: &Parts, from: &Caller) -> Result<Verifier, AdminError> {
    let verifier = Verifier::new(&cfg.management.passkey_origin).ok_or_else(|| {
        let detail = "management.passkey-origin is not set, so passkeys are off";
        AdminError::new(state, 404, "passkeys_disabled", detail)
    })?;
    if !from_its_page(cfg, parts, from.trusted_proxy) {
        return Err(refused(state, StatusCode::FORBIDDEN, OTHER_ORIGIN));
    }
    Ok(verifier)
}

/// The management key, sent again, and a live session beside it. Returns the session's digest.
async fn key_and_session(
    state: &Management,
    cfg: &Config,
    parts: &Parts,
    from: &Caller,
) -> Result<[u8; 32], AdminError> {
    from_the_dashboard(state, cfg, parts, from)?;
    let key = provided_key(&parts.headers);
    state
        .access
        .authenticate(cfg, &from.ip, from.local, key, &state.work)
        .await
        .map_err(|(status, message)| refused(state, status, &message))?;
    let ids = cookie_ids(&parts.headers);
    let session = state.access.sessions.live(cfg, &ids, Instant::now());
    session.ok_or_else(|| refused(state, StatusCode::UNAUTHORIZED, EXPIRED))
}

/// A JSON body of at most [`BODY_LIMIT`].
async fn read<T: DeserializeOwned>(state: &Arc<Management>, body: Body) -> Result<T, AdminError> {
    let body = LimitedBody::<BODY_LIMIT>::from_request(Request::new(body), state).await?;
    body.json(state, None)
}

fn label(state: &Management, sent: &str) -> Result<String, AdminError> {
    let label = sent.trim();
    let pointer = Some("/label");
    if label.is_empty() || label.chars().count() > LABEL_LIMIT || label.chars().any(char::is_control) {
        let detail = "the label must have 1 to 64 characters and no control character";
        let refused = error_at(state, 400, "invalid_value", detail, None, pointer, &[]);
        return Err(AdminError(Box::new(refused)));
    }
    if ck_config::sensitive::found(label) {
        let refused = error_at(state, 400, "sensitive_value", SENSITIVE, None, pointer, &[]);
        return Err(AdminError(Box::new(refused)));
    }
    Ok(label.to_owned())
}

/// List the passkeys
///
/// The passkeys that can sign in to the dashboard, oldest first. All of them without `limit`.
#[utoipa::path(
    get,
    path = "/admin/v0/passkeys",
    operation_id = "listPasskeys",
    tag = "passkeys",
    params(
        ("limit" = Option<u32>, Query, minimum = 1, description = "How many passkeys to answer at most."),
        ("marker" = Option<String>, Query, description = "Answer the passkeys after the one with this id."),
    ),
    responses(
        (status = 200, description = "The passkeys.", body = DashboardPasskeys, headers(
            ("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 400, response = Errors),
    ),
)]
pub(super) async fn list_passkeys(
    State(state): State<Arc<Management>>,
    AdminQuery(query): AdminQuery<ListQuery>,
) -> Result<Response, AdminError> {
    let all = state.config.passkeys();
    let (page, next) = config_page::page(all, query.limit, query.marker.as_deref(), |passkey| &passkey.id)
        .ok_or_else(|| AdminError::new(&state, 400, "invalid_query", "no passkey has the marker's id"))?;
    let links = next.map(|marker| {
        let limit = query.limit.map(|limit| limit.to_string());
        config_page::link("next", "passkeys", &[("limit", limit), ("marker", Some(marker))])
    });
    let body = DashboardPasskeys {
        passkeys: page.into_iter().map(DashboardPasskey::from).collect(),
        links: links.into_iter().collect(),
    };
    Ok(send(&state, StatusCode::OK, &body, None))
}

/// Start adding a passkey
///
/// Answers the options with which the browser creates a passkey. Needs a live session and, beside
/// it, the management key again as `Authorization: Bearer <key>`; a wrong or missing key counts
/// toward the ban of the address. Only the page at `management.passkey-origin` may ask, and 404
/// `passkeys_disabled` says that the setting is empty. An address may have 8 attempts under way.
/// No precondition applies: nothing is stored yet.
#[utoipa::path(
    post,
    path = "/admin/v0/passkeys/register/options",
    operation_id = "startPasskeyEnrolment",
    tag = "passkeys",
    request_body(content = PasskeyEnrolment, description = "The passkey to add."),
    responses(
        (status = 200, description = "The options for the browser.", body = PasskeyCeremony, headers(
            ("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 400, response = Errors),
        (status = 404, response = Errors),
        (status = 409, response = Errors),
        (status = 429, response = Errors),
    ),
    security(("managementKey" = [], "dashboardSession" = [], "dashboardHeader" = [])),
)]
pub(super) async fn start_passkey_enrolment(State(state): State<Arc<Management>>, req: Request) -> Response {
    answer(start(&state, req).await.into_response())
}

async fn start(state: &Arc<Management>, req: Request) -> Result<Response, AdminError> {
    let (parts, body) = req.into_parts();
    let from = caller(state, &parts);
    let cfg = state.rt.config();
    let session = key_and_session(state, &cfg, &parts, &from).await?;
    let verifier = at_the_origin(state, &cfg, &parts, &from)?;
    let sent: PasskeyEnrolment = read(state, body).await?;
    let label = label(state, &sent.label)?;
    // The body may take its time, and the session may have ended meanwhile.
    if !state.access.sessions.holds(&session) {
        return Err(not_accepted(state));
    }
    let passkeys = state.config.passkeys();
    if passkeys.len() >= MAX_PASSKEYS {
        return Err(AdminError::new(state, 409, "passkey_limit", PASSKEY_LIMIT));
    }
    let known = passkeys
        .iter()
        .find_map(|held| Uuid::from_slice(&held.user_handle).ok());
    let user_handle = *state.passkeys.user.get_or_init(|| known.unwrap_or_else(Uuid::new_v4));
    let here = passkeys.into_iter().filter(|held| held.rp_id == verifier.rp_id);
    let (public_key, pending) = verifier.start_enrolment(user_handle, here.map(|held| held.credential_id).collect());
    let ceremony = Ceremony {
        origin: verifier.origin,
        purpose: Purpose::Enrol {
            session,
            label,
            user_handle,
            state: pending,
        },
    };
    let begun = state.passkeys.ceremonies.begin(&from.ip, ceremony, Instant::now());
    let ceremony_id = begun.map_err(|left| busy(state, left))?;
    let body = PasskeyCeremony {
        ceremony_id,
        public_key,
    };
    Ok(send(state, StatusCode::OK, &body, None))
}

/// Finish adding a passkey
///
/// Stores the passkey that the browser created. Needs the session that asked for the options,
/// which stand for the management key this once. An attempt is spent by its first answer, right
/// or wrong; 401 `passkey_refused` says to start again. A 409 says that the passkey is there
/// already or that 16 are. After a 503 the passkey is not confirmed and may still appear later:
/// look at the list before adding it again. No precondition applies: the passkey is new.
#[utoipa::path(
    post,
    path = "/admin/v0/passkeys/register/finish",
    operation_id = "finishPasskeyEnrolment",
    tag = "passkeys",
    request_body(content = PasskeyCreation, description = "The browser's answer, at most 32 KiB."),
    responses(
        (status = 201, description = "The passkey is stored.", body = DashboardPasskey, headers(
            ("X-Request-Id" = String, description = "Id of this request, also in the access log."),
            ("Location" = String, description = "The passkey, relative to the URL of this request."))),
        (status = 400, response = Errors),
        (status = 404, response = Errors),
        (status = 409, response = Errors),
    ),
    security(("dashboardSession" = [], "dashboardHeader" = [])),
)]
pub(super) async fn finish_passkey_enrolment(State(state): State<Arc<Management>>, req: Request) -> Response {
    answer(finish(&state, req).await.into_response())
}

async fn finish(state: &Arc<Management>, req: Request) -> Result<Response, AdminError> {
    let (parts, body) = req.into_parts();
    let from = caller(state, &parts);
    let cfg = state.rt.config();
    from_the_dashboard(state, &cfg, &parts, &from)?;
    let ids = cookie_ids(&parts.headers);
    (state.access.authenticate_session(&cfg, &from.ip, from.local, &ids))
        .map_err(|(status, message)| refused(state, status, &message))?;
    let verifier = at_the_origin(state, &cfg, &parts, &from)?;
    let sent: PasskeyCreation = read(state, body).await?;
    let now = Instant::now();
    let Some(Ceremony {
        origin,
        purpose:
            Purpose::Enrol {
                session,
                label,
                user_handle,
                state: pending,
            },
    }) = state.passkeys.ceremonies.take(&sent.ceremony_id, now)
    else {
        return Err(not_accepted(state));
    };
    let sessions = &state.access.sessions;
    let same_session = ids.iter().any(|id| sessions.live(&cfg, &[*id], now) == Some(session));
    if origin != verifier.origin || !same_session {
        return Err(not_accepted(state));
    }
    blocking(state.clone(), move |state| {
        // The library refuses one that the options excluded, and does not say that this is why.
        let known = state
            .config
            .passkeys()
            .into_iter()
            .any(|held| held.rp_id == verifier.rp_id && held.credential_id == sent.credential.raw_id);
        if known {
            return Err(AdminError::new(state, 409, "passkey_exists", PASSKEY_EXISTS));
        }
        let enrolled = verifier.finish_enrolment(&sent.credential, &pending);
        let enrolled = enrolled.ok_or_else(|| not_accepted(state))?;
        let new = NewPasskey {
            rp_id: verifier.rp_id,
            credential_id: enrolled.credential_id,
            user_handle: user_handle.as_bytes().to_vec(),
            label,
            record_version: RECORD_VERSION,
            record: enrolled.record,
        };
        let added = state.config.add_passkey(new).map_err(|e| unsaved(state, &e))?;
        // A sign-out, another key or a deletion ended the session while the passkey was stored:
        // whoever did that must not find it afterwards, nor a session that it opened meanwhile.
        if !state.access.sessions.holds(&session) {
            remove(state, &added.id, added.rev)?;
            return Err(not_accepted(state));
        }
        let location = HeaderValue::try_from(format!("../{}", added.id)).expect("a UUID");
        let mut response = send(state, StatusCode::CREATED, &DashboardPasskey::from(added), None);
        response.headers_mut().insert(header::LOCATION, location);
        Ok(response)
    })
    .await
}

/// Delete a passkey
///
/// The passkey signs in no more. Needs a live session and, beside it, the management key again,
/// as adding one does. Every dashboard session ends, the caller's too, and so does every passkey
/// sign-in or enrolment under way, because one of them may be the lost device's. That holds after
/// a 503 as well, when the deletion itself is not confirmed. Works while passkeys are off.
#[utoipa::path(
    delete,
    path = "/admin/v0/passkeys/{id}",
    operation_id = "deletePasskey",
    tag = "passkeys",
    params(
        ("id" = String, Path, description = "Id of the passkey."),
        ("If-Match" = String, Header, description = "The passkey's `rev` as an ETag, such as `\"1\"`."),
    ),
    responses(
        (status = 204, description = "The passkey is gone and every session has ended.", headers(
            ("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 400, response = Errors),
        (status = 404, response = Errors),
        (status = 412, response = Errors),
        (status = 428, response = Errors),
    ),
    security(("managementKey" = [], "dashboardSession" = [], "dashboardHeader" = [])),
)]
pub(super) async fn delete_passkey(State(state): State<Arc<Management>>, req: Request) -> Response {
    answer(delete(&state, req).await.into_response())
}

async fn delete(state: &Arc<Management>, req: Request) -> Result<Response, AdminError> {
    let (mut parts, _) = req.into_parts();
    let from = caller(state, &parts);
    let cfg = state.rt.config();
    key_and_session(state, &cfg, &parts, &from).await?;
    let id: String = extract::path(&mut parts, state).await?;
    let Conditions { condition, .. } = Conditions::<false>::from_request_parts(&mut parts, state).await?;
    blocking(state.clone(), move |state| {
        let held = state.config.passkeys().into_iter().find(|held| held.id == id);
        let held = held.ok_or_else(|| AdminError::new(state, 404, "not_found", "no such passkey"))?;
        let named = match condition {
            Some(Precondition::Revision(rev)) => rev == held.rev,
            Some(Precondition::AnyRevision(revs)) => revs.contains(&held.rev),
            Some(Precondition::Exists) | None => false,
        };
        if !named {
            let detail = "If-Match does not name the passkey's revision";
            return Err(AdminError::new(state, 412, "precondition_failed", detail));
        }
        remove(state, &held.id, held.rev)?;
        let no_store = [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))];
        Ok((StatusCode::NO_CONTENT, no_store).into_response())
    })
    .await
}
