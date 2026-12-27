use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ck_provider::copilot_auth::{CopilotAuth, save_login};
use ck_provider::login_store::LoginSave;

use super::super::{
    Management, Outcome, SESSION_TTL, cancelled, exec_text, login_client, random_state, save_if_pending, settle,
    spawn_login, start_failed, with_cause,
};
use super::{AdminError, StartedSignIn, device_started};

/// GitHub's device flow; the credential is stored only once the account has a Copilot token.
pub(super) async fn start_copilot(state: Arc<Management>) -> Result<StartedSignIn, AdminError> {
    let Some(sid) = random_state() else {
        return Err(start_failed(&state, "failed to generate state parameter"));
    };
    let mut auth = CopilotAuth::new(login_client(&state));
    if let Some(base) = &state.login_base {
        auth = auth.with_oauth_host(base);
    }
    let Ok(code) = auth.start_device_flow().await else {
        return Err(start_failed(&state, "failed to start device authorization flow"));
    };
    // The session outlives the code, so the code's own expiry is what ends the sign-in.
    let ttl = SESSION_TTL + Duration::from_secs(code.expires_in.into());
    let id = state.oauth.register_for(&sid, "copilot", ttl);
    let url = code.verification_uri.clone();
    let expires = Some(i64::from(code.expires_in));
    let started = device_started(id, "copilot", url, &code.user_code, expires);
    let worker = state.clone();
    let flow_sid = sid.clone();
    spawn_login(&state, &flow_sid, "copilot", None, async move {
        let waited = tokio::select! {
            b = auth.wait_for_authorization(&code) => b,
            () = cancelled(&worker, &sid, "copilot") => return,
        };
        let outcome = match waited {
            _ if !worker.oauth.is_pending(&sid, "copilot") => Outcome::Cancelled,
            Err(e) => Outcome::Failed(with_cause("Authentication failed", &exec_text(&e))),
            Ok(bundle) => {
                let write = |dir: PathBuf, bundle, save: LoginSave| save_login(&dir, &bundle, Some(&save));
                save_if_pending(&worker, &sid, "copilot", bundle, write, "Failed to save token to file").await
            }
        };
        settle(&worker, &sid, outcome).await;
    });
    Ok(started)
}
