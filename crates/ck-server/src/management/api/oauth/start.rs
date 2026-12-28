//! Starting a sign-in (Go `StartOAuthV8`), one module per provider.

use ck_config::gostr::GoStr;
use ck_provider::kimi_auth::{DOMAIN_AI, DOMAIN_COM};
use std::sync::Arc;

use super::admin::AdminError;
use super::v0::sign_ins::StartedSignIn;
use super::{Management, admit_grant_work, recovery_required};

mod antigravity;
mod claude;
mod codex;
mod copilot;
mod devin;
mod kimi;
mod meta;
mod xai;

use antigravity::start_antigravity;
pub(super) use claude::start_claude;
pub(super) use codex::start_codex;
use copilot::start_copilot;
use devin::start_devin;
use kimi::start_kimi;
use meta::start_meta;
use xai::start_xai;

/// With `webui`, also listen on the provider's local callback port.
pub(in super::super) async fn start(
    state: Arc<Management>,
    provider: &str,
    webui: bool,
) -> Result<StartedSignIn, AdminError> {
    if !admit_grant_work(&state).await {
        return Err(recovery_required(&state));
    }
    match provider.trim().go_lower().as_str() {
        "claude" => start_claude(state, webui).await,
        "codex" => start_codex(state, webui).await,
        "antigravity" => start_antigravity(state, webui).await,
        "kimi" => start_kimi(state, DOMAIN_COM).await,
        "kimi-ai" => start_kimi(state, DOMAIN_AI).await,
        "meta" => start_meta(state).await,
        "copilot" => start_copilot(state).await,
        "xai" => start_xai(state).await,
        "devin" => start_devin(state).await,
        _ => {
            let detail = "this server signs in to no such provider";
            Err(AdminError::new(&state, 404, "provider_not_found", detail))
        }
    }
}

/// The answer for a started device login.
fn device_started(
    id: String,
    provider: &'static str,
    url: String,
    user_code: &str,
    expires_in: Option<i64>,
) -> StartedSignIn {
    let mut started = StartedSignIn::new(id, provider, "device", url);
    started.user_code = Some(user_code.trim().to_owned()).filter(|code| !code.is_empty());
    started.expires_in = expires_in;
    started
}
