use std::path::PathBuf;
use std::sync::Arc;

use ck_provider::exec::{ExecError, FailureScope};
use ck_provider::login_store::LoginSave;

use super::super::errors::{LoginFailure, failed_step};

use super::super::{
    ANTHROPIC_CALLBACK_PORT, Management, Outcome, admit_grant_work, exec_text, fail_session, global_proxy,
    login_client, save_if_pending, settle, spawn_login, start_failed, start_forwarder, wait_for_callback,
};
use super::{AdminError, StartedSignIn};

/// Go `RequestAnthropicToken`.
pub(in super::super) async fn start_claude(state: Arc<Management>, webui: bool) -> Result<StartedSignIn, AdminError> {
    use ck_provider::claude_login::ManagedLogin;
    let login = match ManagedLogin::start() {
        Ok(l) => l,
        Err(_) => return Err(start_failed(&state, "failed to generate PKCE codes")),
    };
    let id = state.oauth.register(&login.state, "claude");
    let forwarder = if webui {
        match start_forwarder(&state, ANTHROPIC_CALLBACK_PORT, "/anthropic/callback").await {
            Ok(listener) => Some(listener),
            Err(message) => return Err(start_failed(&state, message)),
        }
    } else {
        None
    };
    let (url, sid) = (login.url.clone(), login.state.clone());
    let worker = state.clone();
    let forwarder = forwarder.map(|listener| (ANTHROPIC_CALLBACK_PORT, listener));
    spawn_login(&state, &sid, "claude", forwarder, async move {
        if let Some(code) = wait_for_callback(&worker, &login.state, "claude", "Bad request").await {
            if !admit_grant_work(&worker).await {
                return fail_session(&worker, &login.state, "credential recovery required");
            }
            let exchanged = match &worker.login_base {
                Some(base) => {
                    let oauth = ck_provider::oauth::OAuth::with_endpoints(
                        login_client(&worker),
                        &format!("{base}/v1/oauth/token"),
                        &format!("{base}/api/oauth/profile"),
                        &format!("{base}/api/oauth/claude_cli/roles"),
                    );
                    login.exchange_with(&oauth, &code).await
                }
                None => login.exchange(&code, &global_proxy(&worker)).await,
            };
            let outcome = match exchanged {
                Ok(patch) => {
                    let write = |dir: PathBuf, patch, save: LoginSave| {
                        ManagedLogin::save(&dir, patch, Some(&save)).map_err(|e| exec_text(&e))
                    };
                    save_if_pending(
                        &worker,
                        &login.state,
                        "claude",
                        patch,
                        write,
                        "Failed to save authentication tokens",
                    )
                    .await
                }
                Err(error) => Outcome::Failed(failed_step(
                    "claude",
                    "Failed to exchange authorization code for tokens",
                    cause(&error),
                )),
            };
            settle(&worker, &login.state, outcome).await;
        }
    });
    Ok(StartedSignIn::new(id, "claude", "browser", url))
}

fn cause(error: &ExecError) -> LoginFailure {
    if error.body.as_ref() == b"Claude token acquisition timed out" {
        LoginFailure::Timeout
    } else if error.scope == FailureScope::Transport {
        LoginFailure::Transport
    } else if error.body.starts_with(b"Claude OAuth acquisition failed") {
        LoginFailure::Http(error.status)
    } else {
        LoginFailure::InvalidResponse
    }
}
