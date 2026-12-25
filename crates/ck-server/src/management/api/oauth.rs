//! Management-started logins (Go auth_files_provider_oauth.go, oauth_sessions.go,
//! oauth_callback.go, auth_files_oauth_callback.go, auth_files_v8.go), behind
//! `/admin/v0/sign-ins` ([`super::v0::sign_ins`]).
//!
//! A login has two names. Its `state` is the secret that binds the provider's answer to it,
//! and leaves the server only inside the provider's address. Its id is another random value:
//! it stands in paths, which are logged, and is worth nothing without the management key.
//!
//! Go hands callbacks to the waiting login through `.oauth-<provider>-<state>.oauth`
//! files in auth-dir; cooker keeps the callback with the pending session in
//! memory, so nothing extra appears in the watched directory.

use std::sync::Arc;
use std::time::Duration;

use ck_provider::proxy::Proxy;

use super::admin::AdminError;
use super::{Management, admin, auth_files, siwc, v0};
use crate::runtime::state::OAuthDelivery as Delivery;

mod callback;
mod errors;
mod forwarder;
mod save;
mod sessions;
mod start;
#[cfg(test)]
mod tests;
mod worker;

pub(super) use callback::{CallbackRequest, Refused, accept, accept_pasted, agree, install_callback_sink};
pub(super) use forwarder::Forwarder;
pub(crate) use save::{HeldLogin, LoginRejected, login_render_error};
pub(super) use sessions::Sessions;
pub(super) use start::start;
pub(super) use worker::{PANIC_MESSAGE, panicked};

use errors::{exec_text, with_cause};
use forwarder::{start_forwarder, stop_forwarder};
use save::{Outcome, fail_session, save_if_pending, settle};
pub(crate) use sessions::normalize_callback_provider;
use sessions::valid_state;
use worker::{cancelled, next_callback, spawn_login, wait_for_callback};

const SESSION_TTL: Duration = Duration::from_secs(30 * 60);
/// Go `oauthCompletedSessionTTL`, for a binding failed by a file change. A completed
/// sign-in keeps [`SESSION_TTL`] instead.
const COMPLETED_TTL: Duration = Duration::from_secs(60);
const CALLBACK_WAIT: Duration = Duration::from_secs(5 * 60);
const ANTHROPIC_CALLBACK_PORT: u16 = 54545;
const CODEX_CALLBACK_PORT: u16 = 1455;

/// The sign-in could not start.
pub(super) fn start_failed(state: &Management, message: &str) -> AdminError {
    AdminError::new(state, 500, "sign_in_failed", message)
}

/// The credential store has to recover before a grant is worth asking for.
pub(super) fn recovery_required(state: &Management) -> AdminError {
    let detail = "credential recovery required";
    AdminError::new(state, 503, "credential_recovery_required", detail)
}

/// Go `misc.GenerateRandomState`: 16 random bytes, hex.
fn random_state() -> Option<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).ok()?;
    Some(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// `requests.proxy-url`, which Go's auth services use.
fn global_proxy(state: &Management) -> Proxy {
    let cfg = state.rt.config();
    let global = cfg
        .document
        .get("requests")
        .and_then(|r| r.get("proxy-url"))
        .and_then(serde_yaml_ng::Value::as_str)
        .unwrap_or_default();
    Proxy::parse(global)
}

/// The client for login traffic: the global proxy (else the environment's proxies);
/// local endpoints in tests.
pub(super) fn login_client(state: &Management) -> wreq::Client {
    if state.login_base.is_some() {
        return state.clients.get(&Proxy::Direct);
    }
    state.clients.get(&global_proxy(state))
}

/// New grant work recovers publication before network I/O, without carrying the
/// owner gate over a provider call.
pub(super) async fn admit_grant_work(state: &Arc<Management>) -> bool {
    if state.stopping.is_cancelled() {
        return false;
    }
    let backend = state.rt.store().credential_backend();
    state
        .work
        .clone()
        .spawn_blocking(move || backend.admit_work())
        .await
        .is_ok_and(|result| result.is_ok())
        && !state.stopping.is_cancelled()
}
