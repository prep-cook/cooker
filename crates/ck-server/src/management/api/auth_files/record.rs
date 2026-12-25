//! What the handlers read from a stored credential: names, paths, kind and status.
use crate::management::api::Management;
use ck_provider::credential::{Credential, Source};
use ck_provider::gostr::GoStr;
use std::path::Path;
use std::sync::PoisonError;

pub(in crate::management::api) fn file_name(c: &Credential) -> Option<String> {
    match &c.source {
        Source::File(p) => p.file_name().map(|n| n.to_string_lossy().into_owned()),
        Source::Config { .. } | Source::Runtime => None,
    }
}

/// Go `isRuntimeOnlyAuth`: an AI Studio browser on the `/v1/ws` relay, with no file.
pub(in crate::management::api) fn runtime_only(c: &Credential) -> bool {
    matches!(c.source, Source::Runtime)
}

pub(in crate::management::api) fn path_of(c: &Credential) -> Option<&Path> {
    match &c.source {
        Source::File(p) => Some(p),
        Source::Config { .. } | Source::Runtime => None,
    }
}

pub(super) fn unsafe_name(name: &str) -> bool {
    name.trim().is_empty() || name.contains(['/', '\\'])
}

pub(super) fn ends_json(name: &str) -> bool {
    name.go_lower().ends_with(".json")
}

/// The typed credential port authorizes managed basenames, never host paths.
pub(in crate::management::api) fn managed_name(name: &str) -> bool {
    !unsafe_name(name) && ends_json(name) && !name.contains(':') && !name.chars().any(char::is_control)
}

/// The status message of a credential whose type no executor serves.
pub(crate) const UNSUPPORTED_TYPE: &str = "unsupported credential type";

/// Why a credential is disabled: Go's `StatusMessage` for one the management API disabled,
/// or the suspension its document records.
pub(super) fn status_message(state: &Management, c: &Credential) -> &'static str {
    if c.suspended() {
        return "account suspended by the upstream for a terms of service violation";
    }
    let noted = state.disabled_via_api.lock().unwrap_or_else(PoisonError::into_inner);
    if c.disabled && noted.contains(&c.id) {
        "disabled via management API"
    } else {
        ""
    }
}

/// Go `Auth.AuthKind`: `oauth`, `apikey` or unknown.
pub(in crate::management::api) fn auth_kind(c: &Credential) -> Option<&'static str> {
    ck_provider::registry::dynamic::auth_kind(c)
}
