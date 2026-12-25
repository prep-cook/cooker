use std::path::PathBuf;
use std::sync::Arc;

use ck_provider::login_store::{LoginSave, save_login};

use super::super::save::save_xai_login;
use super::super::{
    Management, Outcome, cancelled, exec_text, login_client, random_state, save_if_pending, settle, spawn_login,
    start_failed, with_cause,
};
use super::{AdminError, StartedSignIn, device_started};

/// Go `RequestXAIToken`: device flow; the poller saves the credential file.
pub(super) async fn start_xai(state: Arc<Management>) -> Result<StartedSignIn, AdminError> {
    use ck_provider::xai_auth::{LoginRecord, MAX_POLL_DURATION, XaiAuth, login_record};
    let Some(sid) = random_state() else {
        return Err(start_failed(&state, "failed to generate state parameter"));
    };
    let mut auth = XaiAuth::new(login_client(&state));
    if let Some(base) = &state.login_base {
        auth = auth
            .with_issuer_origin(base)
            .with_min_poll_interval(std::time::Duration::from_millis(10));
    }
    let Ok(code) = auth.start_device_flow().await else {
        return Err(start_failed(&state, "failed to start device authorization flow"));
    };
    let url = match code.verification_uri_complete.trim() {
        "" => code.verification_uri.trim().to_owned(),
        u => u.to_owned(),
    };
    let id = state.oauth.register(&sid, "xai");
    let expires = if code.expires_in > 0 {
        code.expires_in
    } else {
        MAX_POLL_DURATION.as_secs() as i64
    };
    let started = device_started(id, "xai", url, &code.user_code, Some(expires));
    // Go `saveTokenRecord` through the file token store: merged with an existing file.
    let worker = state.clone();
    let flow_sid = sid.clone();
    spawn_login(&state, &flow_sid, "xai", None, async move {
        let waited = tokio::select! {
            t = auth.poll(&code) => t,
            () = cancelled(&worker, &sid, "xai") => return,
        };
        let now = chrono::Utc::now();
        let outcome = match waited {
            _ if !worker.oauth.is_pending(&sid, "xai") => Outcome::Cancelled,
            Err(e) => Outcome::Failed(with_cause("Authentication failed", &exec_text(&e))),
            Ok(tokens) if tokens.access_token.trim().is_empty() => Outcome::Failed("Failed to exchange token".into()),
            Ok(tokens) => {
                // Go `WaitForAuthorization`: RFC 3339 seconds in UTC.
                let last_refresh = now.format("%Y-%m-%dT%H:%M:%SZ").to_string();
                let record = login_record(&tokens, &last_refresh, &code.token_endpoint, now.timestamp_millis());
                let write = |dir: PathBuf, record: LoginRecord, save: LoginSave| {
                    let path = dir.join(&record.file_name);
                    save_login(Some(&save), &[path], || save_xai_login(&dir, record))
                };
                save_if_pending(&worker, &sid, "xai", record, write, "Failed to save token to file").await
            }
        };
        settle(&worker, &sid, outcome).await;
    });
    Ok(started)
}
