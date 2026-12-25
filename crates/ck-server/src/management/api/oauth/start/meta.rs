use std::path::PathBuf;
use std::sync::Arc;

use ck_provider::login_store::LoginSave;

use super::super::{
    Management, Outcome, cancelled, login_client, random_state, save_if_pending, settle, spawn_login, start_failed,
    with_cause,
};
use super::{AdminError, StartedSignIn, device_started};

/// Go `RequestMetaToken`.
pub(super) async fn start_meta(state: Arc<Management>) -> Result<StartedSignIn, AdminError> {
    use ck_provider::meta_auth::{MetaAuth, create_token_storage, save_login};
    const MAX_POLL_SECONDS: i64 = 15 * 60;
    let Some(sid) = random_state() else {
        return Err(start_failed(&state, "failed to generate state parameter"));
    };
    let mut auth = MetaAuth::new(login_client(&state));
    if let Some(base) = &state.login_base {
        auth = auth
            .with_auth_host(base)
            .with_mint_url(&format!("{base}/muse-code/key"));
    }
    let Ok(code) = auth.start_device_flow().await else {
        return Err(start_failed(&state, "failed to start device authorization flow"));
    };
    let url = match code.verification_uri_complete.trim() {
        "" => code.verification_uri.trim().to_owned(),
        u => u.to_owned(),
    };
    let id = state.oauth.register(&sid, "meta");
    let expires = if code.expires_in > 0 {
        code.expires_in
    } else {
        MAX_POLL_SECONDS
    };
    let started = device_started(id, "meta", url, &code.user_code, Some(expires));
    let worker = state.clone();
    let flow_sid = sid.clone();
    spawn_login(&state, &flow_sid, "meta", None, async move {
        let waited = tokio::select! {
            b = auth.wait_for_authorization(&code) => b,
            () = cancelled(&worker, &sid, "meta") => return,
        };
        let now = chrono::Utc::now();
        let outcome = match waited {
            Err(_) if !worker.oauth.is_pending(&sid, "meta") => Outcome::Cancelled,
            Err(e) => Outcome::Failed(with_cause("Authentication failed", &e)),
            Ok(_) if !worker.oauth.is_pending(&sid, "meta") => Outcome::Cancelled,
            Ok(bundle) if create_token_storage(&bundle, now).access_token.trim().is_empty() => {
                Outcome::Failed("Failed to exchange token".into())
            }
            Ok(bundle) => {
                let write = move |dir: PathBuf, bundle, save: LoginSave| {
                    save_login(&dir, &bundle, now, Some(&save)).map(|o| o.path)
                };
                save_if_pending(&worker, &sid, "meta", bundle, write, "Failed to save token to file").await
            }
        };
        settle(&worker, &sid, outcome).await;
    });
    Ok(started)
}
