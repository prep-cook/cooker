//! GitHub Copilot: renewing the short-lived Copilot token with the GitHub token, and
//! generation over the endpoints each model offers (`exec`).

use ck_config::Config;

use crate::copilot_auth::CopilotAuth;
use crate::credential::{Credential, MetadataPatch};
use crate::exec::{ExecError, FailureScope};
use crate::kimi_http::refresh_due;
use crate::oauth::GITHUB_REFUSED;
use crate::proxy::{GoClients, Proxy, default_client};

mod catalogs;
pub use catalogs::Catalogs;
mod endpoint;
mod exec;
mod models;
pub use exec::{CopilotCapability, DESTINATION};
mod request;
mod response;
mod turns;

/// Provider string of Copilot credentials.
pub const PROVIDER: &str = "copilot";
/// How long before its expiry the Copilot token is renewed.
const REFRESH_LEAD: chrono::Duration = chrono::Duration::minutes(5);

pub struct CopilotExecutor {
    clients: GoClients,
    catalogs: std::sync::Arc<std::sync::RwLock<Catalogs>>,
    oauth_host: Option<String>,
    api_host: Option<String>,
    turns: turns::Turns,
}

impl Default for CopilotExecutor {
    fn default() -> Self {
        Self {
            clients: GoClients::with_default(default_client()),
            catalogs: Default::default(),
            oauth_host: None,
            api_host: None,
            turns: turns::Turns::default(),
        }
    }
}

impl CopilotExecutor {
    /// Sends token renewals to a local mock instead of api.github.com.
    pub fn with_oauth_host(mut self, host: &str) -> Self {
        self.oauth_host = Some(host.to_owned());
        self
    }

    /// Sends requests to a local mock instead of the credential's Copilot host, which is
    /// still checked.
    pub fn with_api_host(mut self, host: &str) -> Self {
        self.api_host = Some(host.to_owned());
        self
    }

    /// The HTTP client for `credential`'s effective proxy.
    fn client(&self, credential: &Credential, cfg: &Config) -> wreq::Client {
        self.clients.get(&Proxy::effective(credential, cfg))
    }

    pub fn needs_prepare_at(&self, credential: &Credential, _cfg: &Config, now: chrono::DateTime<chrono::Utc>) -> bool {
        github_token(credential).is_some() && refresh_due(credential, Some(REFRESH_LEAD), now)
    }

    /// Renews the Copilot token. A GitHub token that is refused needs a new sign-in; any
    /// other failure leaves the current token in place.
    pub async fn prepare(&self, credential: &Credential, cfg: &Config) -> Result<MetadataPatch, ExecError> {
        let Some(github_token) = github_token(credential) else {
            return Ok(MetadataPatch::default());
        };
        let mut auth = CopilotAuth::new(self.client(credential, cfg));
        if let Some(host) = &self.oauth_host {
            auth = auth.with_oauth_host(host);
        }
        let token = auth.exchange(github_token).await.map_err(|e| match e.status {
            401 | 403 => ExecError::local(401, FailureScope::Credential, GITHUB_REFUSED),
            _ => e,
        })?;
        Ok(MetadataPatch {
            set: token.fields(),
            remove: Vec::new(),
        })
    }
}

/// The GitHub token, which a credential holds as its refresh token.
fn github_token(credential: &Credential) -> Option<&str> {
    credential
        .str("refresh_token")
        .map(str::trim)
        .filter(|token| !token.is_empty())
}

#[cfg(test)]
#[path = "copilot_tests.rs"]
mod tests;
