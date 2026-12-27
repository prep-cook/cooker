//! Kimi transport and the delegated Messages execution path.
//!
//! Credential endpoints distinguish Platform from Coding. Platform preserves native model
//! IDs and uses `/anthropic/v1/messages`; Coding retains its model aliases and `/coding` base.
//! Chat and Responses use the execution contract (`kimi_exec`). Responses custom tools stay
//! native.
//! Messages delegates to Claude with Kimi-owned endpoint, nonce, model and reasoning replay.

use std::sync::Arc;

use crate::credential::{Credential, MetadataPatch};
use crate::exec::{ExecError, FailureScope, UsageSink};
use crate::gostr::GoStr;
use crate::json::{self as gj, Kind, Res};
use crate::thinking::{RequestThinking, apply_request_thinking, parse_suffix};
use bytes::Bytes;
use ck_config::Config;

use crate::claude::Delegation;
use crate::kimi_auth::{self, DeviceFlow};
use crate::kimi_edit;
use crate::kimi_http::{
    BUILD_VERSION, client_headers, go_arch, go_os, hostname, refresh_due, rfc3339_local_now, status_error,
};
use crate::kimi_replay::ReplayCache;
use crate::meta_codex::go_trim_space;
use crate::proxy::{GoClients, GoHeaders, Proxy, Upstream, default_client, send_scanned};

mod transport;
pub(crate) use transport::*;
mod normalize;
pub(crate) use normalize::*;
mod policy;
pub(crate) use policy::*;

const REASONING_UNAVAILABLE: &str = "[reasoning unavailable]";

/// Provider strings served by this executor.
pub const PROVIDERS: [&str; 4] = ["kimi", "kimi-ai", "kimi.ai", "kimi.com"];

/// Claude-format traffic goes through the shared `ClaudeExecutor` (`kimi_exec::Contract`); Go
/// embeds one in the Kimi executor for the same purpose.
pub struct KimiExecutor {
    clients: GoClients,
    oauth_host: Option<String>,
    pub(crate) replay: Arc<ReplayCache>,
}

impl Default for KimiExecutor {
    fn default() -> Self {
        Self::with_client(default_client())
    }
}

impl KimiExecutor {
    /// Uses a caller-built client (tests point it at local mocks).
    pub fn with_client(client: wreq::Client) -> Self {
        Self {
            clients: GoClients::with_default(client),
            oauth_host: None,
            replay: Arc::default(),
        }
    }

    /// The HTTP client for `credential`'s effective proxy.
    pub(crate) fn client(&self, credential: &Credential, cfg: &Config) -> wreq::Client {
        self.clients.get(&Proxy::effective(credential, cfg))
    }

    /// Sends token refreshes to a local mock instead of auth.kimi.com / auth.kimi.ai.
    pub fn with_oauth_host(mut self, host: &str) -> Self {
        self.oauth_host = Some(host.to_owned());
        self
    }

    pub fn needs_prepare(&self, credential: &Credential, cfg: &Config) -> bool {
        self.needs_prepare_at(credential, cfg, chrono::Utc::now())
    }

    pub fn needs_prepare_at(&self, credential: &Credential, _cfg: &Config, now: chrono::DateTime<chrono::Utc>) -> bool {
        // Go's refresh loop never schedules API-key-kind credentials.
        !crate::registry::dynamic::is_api_key(credential)
            && refresh_token(credential).is_some()
            && refresh_due(
                credential,
                chrono::Duration::from_std(kimi_auth::REFRESH_LEAD).ok(),
                now,
            )
    }

    /// Refresh grant; Kimi has no other preparation.
    pub async fn prepare(&self, credential: &Credential, cfg: &Config) -> Result<MetadataPatch, ExecError> {
        let Some(refresh) = refresh_token(credential) else {
            return Ok(MetadataPatch::default());
        };
        let domain = kimi_auth::resolve_domain(credential);
        let device_id = credential.str("device_id").unwrap_or_default();
        let mut flow = DeviceFlow::new(self.clients.get(&Proxy::effective(credential, cfg)), domain, device_id);
        if let Some(host) = &self.oauth_host {
            flow = flow.with_oauth_host(host);
        }
        let tokens = flow.refresh(refresh).await?;
        Ok(kimi_auth::refresh_patch(
            credential,
            &tokens,
            &base_url(credential),
            rfc3339_local_now(),
        ))
    }
}

pub(crate) fn delegated(
    credential: &crate::credential::Credential,
    headers: &http::HeaderMap,
) -> (crate::credential::Credential, Delegation) {
    let mut copy = credential.clone();
    delegate_nonce(&mut copy, headers);
    copy.attributes.insert("base_url".into(), claude_base_url(credential));
    let delegation = Delegation {
        upstream_model: coding(credential).then_some(normalize_upstream_model),
        count_upstream: true,
        request_log_provider: Some("kimi"),
    };
    (copy, delegation)
}

#[cfg(test)]
#[path = "kimi_tests.rs"]
mod tests;
