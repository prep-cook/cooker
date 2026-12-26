//! Passkeys of the dashboard: where they can be used, and what is kept while a browser creates
//! or uses one. The operations are in [`super::v0`]; the store keeps the public credentials.
//!
//! A passkey belongs to one origin, `management.passkey-origin`. An enrolment or a sign-in runs
//! only when the request reached the server at that origin and its page sent it. The address is
//! read as for the session cookie: the forwarding headers count from a trusted proxy only.
//!
//! The management key stays a sign-in of its own. A passkey that is refused never leads to a
//! check of the key, and counts toward no ban.
use std::sync::OnceLock;

use axum::http::header;
use axum::http::request::Parts;
use ck_config::Config;
use webauthn_rs::prelude::Uuid;

use super::origin::unlisted_host;
use super::session::{https, request_host, without_default_port};

pub(crate) mod ceremonies;
pub(crate) mod verifier;

/// The layout of a stored record, which [`verifier`] writes and reads.
pub(crate) const RECORD_VERSION: u32 = 1;

/// What the server holds of the ceremonies under way, in memory only.
#[derive(Default)]
pub(crate) struct Passkeys {
    pub(crate) ceremonies: ceremonies::Ceremonies,
    pub(crate) budget: ceremonies::Budget,
    /// The handle of the dashboard's one user, which every passkey carries: that of the stored
    /// passkeys, else a new one. Set by the first enrolment, so that no two begun together differ.
    pub(crate) user: OnceLock<Uuid>,
}

/// The origin this request reached, as a browser writes it.
fn addressed(parts: &Parts, trusted_proxy: bool) -> Option<String> {
    let scheme = if https(parts, trusted_proxy) { "https" } else { "http" };
    let host = request_host(&parts.headers, &parts.uri, trusted_proxy)?;
    let host = without_default_port(scheme, host).to_ascii_lowercase();
    Some(format!("{scheme}://{host}"))
}

/// Whether passkeys can be used at the address of this request. It does not say whether any
/// passkey exists.
pub(crate) fn offered(cfg: &Config, parts: &Parts, trusted_proxy: bool) -> bool {
    let origin = &cfg.management.passkey_origin;
    !origin.is_empty()
        && unlisted_host(cfg, &parts.headers, &parts.uri, trusted_proxy).is_none()
        && addressed(parts, trusted_proxy).as_ref() == Some(origin)
}

/// Whether a page of the passkey origin sent this request to that origin. A browser sends
/// `Origin` with every `POST`, so one without it is refused.
pub(crate) fn from_its_page(cfg: &Config, parts: &Parts, trusted_proxy: bool) -> bool {
    let mut origins = parts.headers.get_all(header::ORIGIN).iter();
    let named = origins.next().map(|origin| origin.as_bytes());
    named == Some(cfg.management.passkey_origin.as_bytes())
        && origins.next().is_none()
        && offered(cfg, parts, trusted_proxy)
}
