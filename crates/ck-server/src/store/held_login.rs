//! A finished sign-in whose credential the store has not accepted yet.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use ck_config::gostr::GoStr;

use super::config_store::{ConfigStore, Pending, State};
use super::credential_store::CredentialDb;

/// A provider's name as sign-ins hold it: lowercased, where it has only letters, digits and
/// hyphens.
pub(crate) fn oauth_provider_key(provider: &str) -> Option<String> {
    let p = provider.trim().go_lower();
    (!p.is_empty()
        && p.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'))
    .then_some(p)
}

/// A deterministic refusal cannot be repaired by retrying local I/O.
#[derive(Debug)]
pub(crate) struct LoginRejected;
impl std::fmt::Display for LoginRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("login result is no longer admissible")
    }
}
impl std::error::Error for LoginRejected {}

// ponytail: legacy writers expose strings, not typed effects. Keep opaque
// failures retryable; migrate this boundary when adding another validation code.
pub(crate) fn login_render_error(error: String) -> anyhow::Error {
    if error.starts_with("auth filestore: invalid metadata weight:")
        || matches!(
            error.as_str(),
            "invalid credential email filename"
                | "claude token storage missing account information"
                | "codex token storage missing account information"
                | "meta token storage missing access token"
        )
    {
        anyhow::Error::new(LoginRejected)
    } else {
        anyhow::Error::msg(error)
    }
}

/// The complete bytes of one render, by destination; `None` removes the file.
pub(crate) type Documents = Vec<(PathBuf, Option<Vec<u8>>)>;
/// The stored names a render wrote over, with the hash each had.
pub(crate) type Destinations = Arc<Mutex<BTreeMap<String, [u8; 32]>>>;

pub(crate) type LoginRenderer = dyn Fn(&State) -> anyhow::Result<Documents> + Send + Sync;

/// The returned provider value stays captured here until complete bytes reach the
/// pending candidate. Cache repair and legacy merge failures can then be retried
/// without exchanging another grant.
pub(crate) struct HeldLogin {
    pub(crate) backend: Weak<CredentialDb>,
    // Issued while pending; UI expiry/cancellation cannot un-consume the result.
    pub(crate) _session: Arc<()>,
    pub(crate) provider: String,
    pub(crate) render: Box<LoginRenderer>,
    pub(crate) destinations: Destinations,
    pub(crate) rejected: Box<dyn Fn() + Send + Sync>,
}
impl HeldLogin {
    pub(super) fn finish(&self, current: &State, pending: &mut Option<Pending>) -> anyhow::Result<()> {
        let backend = self
            .backend
            .upgrade()
            .ok_or_else(|| anyhow::Error::new(LoginRejected))?;
        let documents = (self.render)(current)?;
        backend.retain_login(documents, pending)
    }

    pub(super) fn reject(&self, current: &State, store: &ConfigStore) {
        store.reject_login_sources(
            current,
            &self.destinations.lock().unwrap_or_else(PoisonError::into_inner),
        );
        (self.rejected)();
    }
}
