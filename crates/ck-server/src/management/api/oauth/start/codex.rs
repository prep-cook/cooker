use std::path::PathBuf;
use std::sync::Arc;

use ck_provider::login_store::LoginSave;

use super::super::{
    CODEX_CALLBACK_PORT, Management, Outcome, admit_grant_work, exec_text, fail_session, login_client, random_state,
    save_if_pending, settle, spawn_login, start_failed, start_forwarder, wait_for_callback, with_cause,
};
use super::{AdminError, StartedSignIn};

/// Go `RequestCodexToken`.
pub(in super::super) async fn start_codex(state: Arc<Management>, webui: bool) -> Result<StartedSignIn, AdminError> {
    use ck_provider::codex_oauth::{CodexOAuth, authorize_url, redirect_uri, write_login};
    let Ok((verifier, challenge)) = ck_provider::oauth::pkce() else {
        return Err(start_failed(&state, "failed to generate PKCE codes"));
    };
    let Some(sid) = random_state() else {
        return Err(start_failed(&state, "failed to generate state parameter"));
    };
    let url = authorize_url(&sid, &challenge, CODEX_CALLBACK_PORT);
    let id = state.oauth.register(&sid, "codex");
    let forwarder = if webui {
        match start_forwarder(&state, CODEX_CALLBACK_PORT, "/codex/callback").await {
            Ok(listener) => Some(listener),
            Err(message) => return Err(start_failed(&state, message)),
        }
    } else {
        None
    };
    let worker = state.clone();
    let flow = sid.clone();
    let forwarder = forwarder.map(|listener| (CODEX_CALLBACK_PORT, listener));
    spawn_login(&state, &sid, "codex", forwarder, async move {
        if let Some(code) = wait_for_callback(&worker, &flow, "codex", "Bad Request").await {
            if !admit_grant_work(&worker).await {
                return fail_session(&worker, &flow, "credential recovery required");
            }
            let client = login_client(&worker);
            let oauth = match &worker.login_base {
                Some(base) => CodexOAuth::with_endpoints(
                    client,
                    &format!("{base}/oauth/token"),
                    &format!("{base}/api/accounts/deviceauth/usercode"),
                    &format!("{base}/api/accounts/deviceauth/token"),
                ),
                None => CodexOAuth::new(client),
            };
            let outcome = match oauth
                .exchange(&code, &redirect_uri(CODEX_CALLBACK_PORT), &verifier)
                .await
            {
                Ok(tokens) => {
                    let write = |dir: PathBuf, tokens, save: LoginSave| {
                        write_login(&dir, &tokens, Some(&save)).map_err(|e| exec_text(&e))
                    };
                    save_if_pending(
                        &worker,
                        &flow,
                        "codex",
                        tokens,
                        write,
                        "Failed to save authentication tokens",
                    )
                    .await
                }
                Err(e) => Outcome::Failed(with_cause(
                    "Failed to exchange authorization code for tokens",
                    &exec_text(&e),
                )),
            };
            settle(&worker, &flow, outcome).await;
        }
    });
    Ok(StartedSignIn::new(id, "codex", "browser", url))
}
