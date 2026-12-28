use std::path::PathBuf;
use std::sync::Arc;

use ck_provider::antigravity_auth::AuthError;
use ck_provider::login_store::{LoginSave, save_login};
use serde_json::Value;

use super::super::errors::{LoginFailure, failed_step};
use super::super::sessions::Callback;
use super::super::{
    Management, Outcome, admit_grant_work, login_client, next_callback, random_state, save_if_pending, settle,
    spawn_login, start_failed, start_forwarder,
};
use super::{AdminError, StartedSignIn};

/// Go `RequestAntigravityToken`: the exchange, project check and storage of the CLI login.
pub(super) async fn start_antigravity(state: Arc<Management>, webui: bool) -> Result<StartedSignIn, AdminError> {
    use ck_provider::antigravity_auth::{DEFAULT_CALLBACK_PORT, auth_url, redirect_uri};
    let Some(sid) = random_state() else {
        return Err(start_failed(&state, "failed to generate state parameter"));
    };
    let redirect = redirect_uri(DEFAULT_CALLBACK_PORT);
    let url = auth_url(&sid, &redirect);
    let id = state.oauth.register(&sid, "antigravity");
    let forwarder = if webui {
        match start_forwarder(&state, DEFAULT_CALLBACK_PORT, "/antigravity/callback").await {
            Ok(listener) => Some(listener),
            Err(message) => return Err(start_failed(&state, message)),
        }
    } else {
        None
    };
    let worker = state.clone();
    let flow = sid.clone();
    let forwarder = forwarder.map(|listener| (DEFAULT_CALLBACK_PORT, listener));
    spawn_login(&state, &sid, "antigravity", forwarder, async move {
        if let Some(cb) = next_callback(&worker, &flow, "antigravity").await {
            let outcome = finish_antigravity(&worker, &flow, cb, &redirect).await;
            settle(&worker, &flow, outcome).await;
        }
    });
    Ok(StartedSignIn::new(id, "antigravity", "browser", url))
}

/// The callback's code exchanged for tokens, the account looked up and its credential saved.
async fn finish_antigravity(worker: &Arc<Management>, flow: &str, cb: Callback, redirect: &str) -> Outcome {
    use ck_provider::antigravity_auth::{OAuth, build_auth, required_project, write_login};
    if !cb.error.is_empty() {
        return Outcome::Failed("Authentication failed".into());
    }
    if !cb.state.is_empty() && cb.state != flow {
        return Outcome::Failed("Authentication failed: state mismatch".into());
    }
    if cb.code.is_empty() {
        return Outcome::Failed("Authentication failed: code not found".into());
    }
    if !admit_grant_work(worker).await {
        return Outcome::Failed("credential recovery required".into());
    }
    let client = login_client(worker);
    let oauth = match &worker.login_base {
        Some(base) => OAuth::with_endpoints(
            client,
            &format!("{base}/token"),
            &format!("{base}/oauth2/v2/userinfo?alt=json"),
            base,
            base,
        ),
        None => OAuth::new(client),
    };
    let failed = |message, failure| Outcome::Failed(failed_step("antigravity", message, failure));
    let tokens = match oauth.exchange_code(&cb.code, redirect).await {
        Ok(tokens) if !tokens.access_token.trim().is_empty() => tokens,
        Ok(_) => return failed("Failed to exchange token", LoginFailure::InvalidResponse),
        Err(error) => return failed("Failed to exchange token", cause(&error)),
    };
    let access = tokens.access_token.trim();
    let email = match oauth.user_info(access).await {
        Ok(email) => email,
        Err(error) => return failed("Failed to fetch user info", cause(&error)),
    };
    let project = match required_project(&oauth, access).await {
        Ok(project) => project,
        Err(error) => return failed("Failed to fetch project ID", cause(&error)),
    };
    let record = build_auth(&tokens, &email, &project, chrono::Utc::now());
    let write = |dir: PathBuf, (name, metadata): (String, serde_json::Map<String, Value>), save: LoginSave| {
        let path = dir.join(&name);
        save_login(Some(&save), &[path], || write_login(&dir, &name, &metadata))
    };
    save_if_pending(
        worker,
        flow,
        "antigravity",
        record,
        write,
        "Failed to save token to file",
    )
    .await
}

fn cause(error: &AuthError) -> LoginFailure {
    if let Some(status) = error.status {
        LoginFailure::Http(status)
    } else if error.is_timeout() {
        LoginFailure::Timeout
    } else if error.is_transport() {
        LoginFailure::Transport
    } else {
        LoginFailure::InvalidResponse
    }
}
