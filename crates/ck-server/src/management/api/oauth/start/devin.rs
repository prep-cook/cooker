use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError};

use ck_provider::credential::AccountId;
use ck_provider::devin_auth::{AuthRecord, ExchangeError, save_record};
use ck_provider::login_store::{LoginSave, save_login};

use super::super::errors::{LoginFailure, failed_step};
use super::super::sessions::Callback;
use super::super::{
    CALLBACK_WAIT, Management, Outcome, admit_grant_work, cancelled, fail_session, login_client, next_callback,
    random_state, save_if_pending, settle, spawn_login, start_failed,
};
use super::{AdminError, StartedSignIn};

/// Go `RequestDevinToken`: PKCE login whose callback reaches the main listener's
/// `/callback` (Devin only accepts `http://127.0.0.1:<port>/callback`).
pub(super) async fn start_devin(state: Arc<Management>) -> Result<StartedSignIn, AdminError> {
    use ck_provider::devin_auth::{DevinAuth, generate_pkce};
    let endpoint = state
        .callback_listener
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .ok_or_else(|| start_failed(&state, "callback server unavailable"))?;
    let port = endpoint.local.port();
    let redirect = format!("http://127.0.0.1:{port}/callback");
    let Ok(pkce) = generate_pkce() else {
        return Err(start_failed(&state, "failed to generate PKCE codes"));
    };
    let Some(sid) = random_state() else {
        return Err(start_failed(&state, "failed to generate state parameter"));
    };
    let mut auth = DevinAuth::new(login_client(&state));
    if let Some(base) = &state.login_base {
        auth = auth.with_app_base(base).with_api_base(base).with_server_base(base);
    }
    let url = auth.build_authorization_url(&redirect, &pkce.challenge, &sid);
    let id = state.oauth.register(&sid, "devin");
    let worker = state.clone();
    let flow = sid.clone();
    spawn_login(&state, &sid, "devin", None, async move {
        // Go runs the whole flow under one five-minute context.
        let deadline = tokio::time::Instant::now() + CALLBACK_WAIT;
        let Some(cb) = next_callback(&worker, &flow, "devin").await else {
            return;
        };
        let fail = |message: &str| {
            if worker.oauth.is_pending(&flow, "devin") {
                fail_session(&worker, &flow, message);
            }
        };
        if let Some(message) = callback_refusal(&cb, &flow) {
            return fail(message);
        }
        if !admit_grant_work(&worker).await {
            return fail("credential recovery required");
        }
        let fail_step = |message, cause| {
            if worker.oauth.is_pending(&flow, "devin") {
                fail_session(&worker, &flow, &failed_step("devin", message, cause));
            }
        };
        let exchanged = tokio::select! {
            r = auth.exchange_code(&cb.code, &pkce.verifier) => r.map_err(exchange_cause),
            () = tokio::time::sleep_until(deadline) => Err(LoginFailure::Timeout),
            () = cancelled(&worker, &flow, "devin") => return,
        };
        let token = match exchanged {
            Ok(token) => token,
            Err(cause) => return fail_step("Failed to exchange authorization code for tokens", cause),
        };
        if !worker.oauth.is_pending(&flow, "devin") {
            return;
        }
        let created = tokio::select! {
            r = auth.create_auth_record(&token) => r.map_err(|_| LoginFailure::InvalidResponse),
            () = tokio::time::sleep_until(deadline) => Err(LoginFailure::Timeout),
            () = cancelled(&worker, &flow, "devin") => return,
        };
        let record = match created {
            Ok(record) => record,
            Err(cause) => return fail_step("Failed to create Devin authentication record", cause),
        };
        save_devin(&worker, &flow, record).await;
    });
    Ok(StartedSignIn::new(id, "devin", "browser", url))
}

fn exchange_cause(error: ExchangeError) -> LoginFailure {
    match error {
        ExchangeError::Http(status) => LoginFailure::Http(status),
        ExchangeError::Send(_) | ExchangeError::Read(_) => LoginFailure::Transport,
        ExchangeError::MissingToken => LoginFailure::InvalidResponse,
    }
}

/// Saves the signed-in credential while its session is pending, then settles the session.
async fn save_devin(state: &Arc<Management>, flow: &str, record: AuthRecord) {
    let write = |dir: PathBuf, record: AuthRecord, save: LoginSave| {
        let path = dir.join(&record.file_name);
        save_login(Some(&save), &[path], || save_record(&dir, &record))
    };
    // The sign-in has read the quota already; the file does not keep it.
    let signals = record.quota_signals.clone();
    let signed_in =
        ck_provider::credentials::from_document(Path::new(""), Path::new(&record.file_name), record.metadata.clone())
            .ok()
            .flatten();
    let outcome = save_if_pending(
        state,
        flow,
        "devin",
        record,
        write,
        "Failed to save authentication tokens",
    )
    .await;
    // Before the session reports success, so a list read then shows the quota.
    if let (Outcome::Saved(_), Some(credential)) = (&outcome, signed_in) {
        let account = AccountId::of(&credential);
        state.rt.executors.devices.devin.observe_quota(&account, signals);
    }
    settle(state, flow, outcome).await;
}

/// Why the callback cannot be exchanged: Go's checks, in its order and words.
fn callback_refusal(cb: &Callback, flow: &str) -> Option<&'static str> {
    if cb.state != flow {
        return Some("State code error");
    }
    if !cb.error.is_empty() {
        return Some("Devin authorization denied");
    }
    if cb.code.trim().is_empty() {
        return Some("Missing authorization code");
    }
    None
}
