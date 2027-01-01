//! Demand-driven quota reads share a per-login slot and a process-wide worker limit.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ck_config::Config;
use ck_provider::credential::Credential;
use ck_provider::proxy::Proxy;
use ck_provider::reported_quota::{Failure, Reader};
use serde_json::Value;
use tokio::time::Instant;

use crate::Runtime;
use crate::management::api::{
    api_call,
    quota_probe::{self, CredentialQuota},
};
use crate::runtime::credential_store::{QueuedRefresh, RefreshTrigger, Registered};

const INTERVAL: Duration = Duration::from_secs(15 * 60);
pub(crate) const MAX_READINGS: usize = 4;

#[derive(Default)]
pub(crate) struct Reports(Mutex<HashMap<String, Arc<Slot>>>);

#[derive(Default)]
struct Slot {
    running: Arc<tokio::sync::Mutex<()>>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    attempted_at: Option<Instant>,
    quota: Option<Arc<CredentialQuota>>,
}

#[derive(Debug)]
pub(crate) enum Error {
    Unsupported,
    Declared(String),
    BuiltIn(Failure),
}

impl From<Failure> for Error {
    fn from(error: Failure) -> Self {
        Self::BuiltIn(error)
    }
}

impl Reports {
    fn slot(&self, id: &str) -> Arc<Slot> {
        let mut slots = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        slots
            .get(id)
            .cloned()
            .unwrap_or_else(|| slots.entry(id.to_owned()).or_default().clone())
    }

    pub(crate) fn remove(&self, id: &str) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).remove(id);
    }

    fn get(&self, id: &str) -> Option<Arc<CredentialQuota>> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)?
            .state()
            .quota
            .clone()
    }
}

impl Slot {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn reserve(&self) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        let running = self.running.clone().try_lock_owned().ok()?;
        let due = self.state().attempted_at.is_none_or(|at| at.elapsed() >= INTERVAL);
        due.then_some(running)
    }
}

impl Runtime {
    fn quota_slot(&self, credential: &Credential) -> Option<Arc<Slot>> {
        self.store
            .with_quota_login(credential, || self.store.quota_reports.slot(&credential.id))
    }

    pub(crate) fn credential_quota(&self, credential: &Credential) -> Option<CredentialQuota> {
        self.store
            .with_quota_login(credential, || self.store.quota_reports.get(&credential.id))
            .flatten()
            .map(|quota| (*quota).clone())
    }

    pub(crate) fn observe_quota(self: &Arc<Self>, credential: &Arc<Credential>) {
        if Reader::for_credential(credential).is_none()
            || self.codex_refreshes.shutdown.is_cancelled()
            || !self.config().auto_quota()
        {
            return;
        }
        #[cfg(test)]
        if self.quota_reader.get().is_none() && !quota_probe::supports(credential) {
            return;
        }
        let Some(slot) = self.quota_slot(credential) else {
            return;
        };
        let Some(running) = slot.reserve() else { return };
        let (rt, credential) = (self.clone(), credential.clone());
        self.tasks.spawn(async move {
            let _running = running;
            let _ = rt
                .codex_refreshes
                .shutdown
                .run_until_cancelled(rt.read_quota(&credential, &slot, true))
                .await;
        });
    }

    pub(crate) async fn fetch_quota(self: &Arc<Self>, credential: &Credential) -> Result<CredentialQuota, Error> {
        if Reader::for_credential(credential).is_none() && !quota_probe::supports(credential) {
            return Err(Error::Unsupported);
        }
        let slot = self.quota_slot(credential).ok_or(Failure::ProbeFailed)?;
        let _running = slot.running.lock().await;
        self.codex_refreshes
            .shutdown
            .run_until_cancelled(self.read_quota(credential, &slot, false))
            .await
            .unwrap_or(Err(Failure::ProbeFailed.into()))
            .map(|quota| (*quota).clone())
    }

    async fn read_quota(
        &self,
        selected: &Credential,
        slot: &Slot,
        automatic: bool,
    ) -> Result<Arc<CredentialQuota>, Error> {
        let _worker = self.quota_workers.acquire().await.map_err(|_| Failure::ProbeFailed)?;
        let cfg = self.config();
        let (credential, registered) = self.store.get_registered(&selected.id).ok_or(Failure::ProbeFailed)?;
        if registered.since > selected.revision || (automatic && (credential.disabled || !cfg.auto_quota())) {
            return Err(Failure::ProbeFailed.into());
        }
        slot.state().attempted_at = Some(Instant::now());
        let mut quota = if let Some(probe) = credential.metadata.get("quota_probe").and_then(Value::as_object)
            && let Some(quota) = quota_probe::execute(self, &credential, probe, automatic).await
        {
            quota.map_err(Error::Declared)?
        } else {
            self.read_builtin_quota(&credential, registered, &cfg).await?
        };
        quota.observed_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let quota = Arc::new(quota);
        // A concurrent removal or sign-in detached this slot. It cannot receive this result.
        self.store
            .with_quota_login(&credential, || slot.state().quota = Some(quota.clone()))
            .ok_or(Failure::ProbeFailed)?;
        Ok(quota)
    }

    async fn read_builtin_quota(
        &self,
        credential: &Arc<Credential>,
        registered: Registered,
        cfg: &Arc<Config>,
    ) -> Result<CredentialQuota, Error> {
        let reader = Reader::for_credential(credential).ok_or(Error::Unsupported)?;
        let mut current = credential.clone();
        if !current.disabled && self.executors.needs_prepare(&current, cfg) {
            let queued = QueuedRefresh {
                revision: current.revision,
                registered,
                trigger: RefreshTrigger::Quota,
            };
            let prepared = self
                .prepare_credential_with(&current.id, cfg, None, false, None, Some(queued))
                .await;
            current = match prepared {
                Ok(prepared) => prepared.credential(),
                Err(e) if e.status == 409 => self
                    .store
                    .get(&current.id)
                    .filter(|c| c.revision != current.revision && !self.executors.needs_prepare(c, cfg))
                    .ok_or(Failure::ProbeFailed)?,
                Err(_) => return Err(Failure::ProbeFailed.into()),
            };
        }
        self.store
            .with_quota_login(credential, || ())
            .ok_or(Failure::ProbeFailed)?;
        if self.store.grant_blocks(&current) {
            return Err(Failure::ProbeFailed.into());
        }
        let token = api_call::token_for(&current);
        if token.is_empty() {
            return Err(Failure::ProbeFailed.into());
        }
        let proxy = match Proxy::effective(&current, cfg) {
            Proxy::Inherit => Proxy::Direct,
            proxy => proxy,
        };
        #[cfg(test)]
        let reading = {
            let read = self.quota_reader.get().ok_or(Failure::ProbeFailed)?;
            read(reader, token, proxy).await?
        };
        #[cfg(not(test))]
        let reading = {
            let client = self.probe_clients.try_get(&proxy).ok_or(Failure::ProbeFailed)?;
            reader.read(&client, &token).await?
        };
        Ok(reading.into())
    }
}

#[cfg(test)]
pub(crate) type TestReader = Box<
    dyn Fn(
            Reader,
            String,
            Proxy,
        ) -> futures_util::future::BoxFuture<'static, Result<ck_provider::reported_quota::Reading, Failure>>
        + Send
        + Sync,
>;

#[cfg(test)]
mod tests;
