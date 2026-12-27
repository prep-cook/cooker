//! The client key a Realtime caller was admitted under, checked again while its session runs:
//! a session outlives the request that opened it.

use std::sync::Arc;

use chrono::Utc;
use ck_config::Config;
use ck_data_control::{KeyRecord, denied};
use sha2::{Digest, Sha256};

use crate::Runtime;

/// The hash a key's value is remembered by; empty for no value.
pub(super) fn fingerprint(value: &str) -> String {
    if value.is_empty() {
        String::new()
    } else {
        format!("{:x}", Sha256::digest(value.as_bytes()))
    }
}

/// A client key by its id and its value's [`fingerprint`], because ids are used again. Both are
/// empty under open access.
#[derive(Clone, Default)]
pub(super) struct Issuer {
    pub id: String,
    pub value: String,
}

impl Issuer {
    /// The record this key opens under `config`; `None` once it was removed, got another value,
    /// was turned off or expired, or once keys are configured after open access.
    pub fn record<'c>(&self, config: &'c Config) -> Option<KeyRecord<'c>> {
        if self.id.is_empty() {
            return config.open_access().then_some(KeyRecord::Open);
        }
        config
            .client_keys
            .iter()
            .find(|key| key.id == self.id && fingerprint(&key.key) == self.value)
            .filter(|key| denied(key, Utc::now()).is_none())
            .map(|key| KeyRecord::Key(&key.id))
    }

    /// Returns once [`Self::record`] finds none, by a configuration change or by the key's expiry.
    /// A change is read from the installed configuration, which admits requests before it is
    /// announced: the announced one may still lack the key this session was admitted under.
    pub async fn ended(self, rt: Arc<Runtime>) {
        let mut changes = rt.subscribe_config();
        loop {
            let config = rt.config();
            if self.record(&config).is_none() {
                return;
            }
            let key = config.client_keys.iter().find(|key| key.id == self.id);
            let expires_at = key.and_then(|key| key.expires_at);
            let expired = async {
                match expires_at {
                    Some(at) => tokio::time::sleep((at - Utc::now()).to_std().unwrap_or_default()).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = expired => {}
                change = changes.next() => if change.is_none() {
                    return;
                },
            }
        }
    }
}
