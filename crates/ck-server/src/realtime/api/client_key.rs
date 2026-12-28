//! The client key a Realtime caller was admitted under, checked again while its session runs:
//! a session outlives the request that opened it.

use std::sync::Arc;

use chrono::Utc;
use ck_config::Config;
use ck_data_control::{KeyRecord, denied};
use sha2::{Digest, Sha256};

use super::vad::Detection;
use crate::Runtime;
use ck_provider::exec_session::Frame;
use futures_util::stream::{self, BoxStream, StreamExt};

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

    pub fn limited(&self, config: &Config) -> bool {
        config
            .client_keys
            .iter()
            .any(|key| key.id == self.id && key.limit.is_some())
    }
}

pub(super) type Watch = BoxStream<'static, Frame>;

impl Issuer {
    /// A call's data channel controls automatic replies, even when a sideband is attached.
    /// Keep the watch alive between messages so only config changes recheck the key.
    pub fn watch(self, rt: Arc<Runtime>, manual: bool, detection: Option<Detection>) -> Watch {
        let changes = rt.subscribe_config();
        stream::unfold(
            (self, rt, changes, manual, detection),
            |(issuer, rt, mut changes, mut manual, detection)| async move {
                loop {
                    let config = rt.config();
                    issuer.record(&config)?;
                    let key = config.client_keys.iter().find(|key| key.id == issuer.id);
                    let limited = key.is_some_and(|key| key.limit.is_some());
                    if limited
                        && !manual
                        && let Some(update) = detection.as_ref().and_then(Detection::update)
                    {
                        return Some((update, (issuer, rt, changes, true, detection)));
                    }
                    manual = limited;
                    let expires_at = key.and_then(|key| key.expires_at);
                    let expired = async {
                        match expires_at {
                            Some(at) => tokio::time::sleep((at - Utc::now()).to_std().unwrap_or_default()).await,
                            None => std::future::pending().await,
                        }
                    };
                    tokio::select! {
                        () = expired => {},
                        change = changes.next() => { change?; }
                    }
                }
            },
        )
        .boxed()
    }
}
