use std::path::PathBuf;
use std::sync::Arc;

use ck_provider::login_store::{LoginSave, save_login};

use super::super::{
    Management, Outcome, cancelled, exec_text, login_client, random_state, save_if_pending, settle, spawn_login,
    start_failed, with_cause,
};
use super::{AdminError, StartedSignIn, device_started};

/// Go `requestKimiTokenWithDomain`.
pub(super) async fn start_kimi(state: Arc<Management>, domain: String) -> Result<StartedSignIn, AdminError> {
    use ck_provider::kimi_auth::{DeviceFlow, is_ai_domain, login_record, write_login};
    let provider = if is_ai_domain(&domain) { "kimi-ai" } else { "kimi" };
    let Some(sid) = random_state() else {
        return Err(start_failed(&state, "failed to generate state parameter"));
    };
    let mut flow = DeviceFlow::new(login_client(&state), &domain, "");
    if let Some(base) = &state.login_base {
        flow = flow.with_oauth_host(base);
    }
    let Ok(code) = flow.request_device_code().await else {
        return Err(start_failed(&state, "failed to generate authorization url"));
    };
    let url = if code.verification_uri_complete.is_empty() {
        code.verification_uri.clone()
    } else {
        code.verification_uri_complete.clone()
    };
    let id = state.oauth.register(&sid, provider);
    let started = device_started(
        id,
        provider,
        url,
        &code.user_code,
        (code.expires_in > 0).then_some(code.expires_in),
    );
    let worker = state.clone();
    let flow_sid = sid.clone();
    spawn_login(&state, &flow_sid, provider, None, async move {
        let polled = tokio::select! {
            t = flow.poll(&code) => t,
            () = cancelled(&worker, &sid, provider) => return,
        };
        let outcome = match polled {
            Ok(tokens) => {
                let mut record = login_record(
                    provider,
                    &tokens,
                    flow.device_id(),
                    chrono::Utc::now().timestamp_millis(),
                );
                // Go records the requested domain as given.
                record.metadata.insert("domain".into(), domain.clone().into());
                let write = |dir: PathBuf, record: ck_provider::kimi_auth::LoginRecord, save: LoginSave| {
                    let path = dir.join(&record.file_name);
                    save_login(Some(&save), &[path], || {
                        write_login(&dir, &record).map_err(|e| exec_text(&e))
                    })
                };
                save_if_pending(
                    &worker,
                    &sid,
                    provider,
                    record,
                    write,
                    "Failed to save authentication tokens",
                )
                .await
            }
            Err(_) if !worker.oauth.is_pending(&sid, provider) => Outcome::Cancelled,
            Err(e) => Outcome::Failed(with_cause("Authentication failed", &exec_text(&e))),
        };
        settle(&worker, &sid, outcome).await;
    });
    Ok(started)
}
