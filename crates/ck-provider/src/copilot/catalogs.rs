//! Per-login directories owned by the executor. The credential watcher is the only writer.

use std::collections::HashMap;
use std::sync::{Arc, PoisonError, RwLockReadGuard};
use std::time::Duration;

use ck_config::Config;
use futures_util::{StreamExt, stream};
use sha2::{Digest, Sha256};
use tokio::time::Instant;

use super::{CopilotExecutor, PROVIDER, github_token, models};
use crate::credential::Credential;
use crate::kimi_http::expiration;
use crate::registry::dynamic::Spec;

const RETRY: Duration = Duration::from_secs(5 * 60);

#[derive(Default)]
pub struct Catalogs {
    generation: u64,
    accounts: HashMap<String, Account>,
}

struct Account {
    login: [u8; 32],
    access: [u8; 32],
    next: Instant,
    models: Option<Vec<Spec>>,
}

/// A replacement file must not inherit its predecessor's models. Renewing the short-lived
/// token, on the other hand, leaves the login unchanged.
fn login(c: &Credential) -> [u8; 32] {
    Sha256::digest(github_token(c).or_else(|| c.str("access_token")).unwrap_or_default()).into()
}

fn access(c: &Credential) -> [u8; 32] {
    Sha256::digest(c.str("access_token").unwrap_or_default()).into()
}

impl Catalogs {
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub(crate) fn get(&self, c: &Credential) -> Option<Vec<Spec>> {
        let account = self.accounts.get(&c.id)?;
        if account.login != login(c) {
            return None;
        }
        account.models.clone()
    }

    fn update(&mut self, c: &Credential, models: Option<Vec<Spec>>, interval: Duration) {
        let next = Instant::now() + if models.is_some() { interval } else { RETRY };
        let access = access(c);
        let account = self.accounts.entry(c.id.clone()).or_insert_with(|| Account {
            login: login(c),
            access,
            next,
            models: None,
        });
        account.access = access;
        account.next = next;
        match models {
            Some(models) if account.models.as_ref() != Some(&models) => {
                account.models = Some(models);
                self.generation += 1;
            }
            None => tracing::warn!("Copilot model refresh failed; keeping last valid catalog"),
            _ => {}
        }
    }
}

impl CopilotExecutor {
    pub fn catalogs(&self) -> RwLockReadGuard<'_, Catalogs> {
        self.catalogs.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// Fetch newly signed-in and due accounts, then wait for the next refresh. A change to
    /// the logins or proxy drops this future before the watcher starts another round.
    pub fn probe_models(
        &self,
        credentials: &[Arc<Credential>],
        cfg: &Config,
        interval: Duration,
    ) -> impl Future<Output = ()> + use<> {
        let active: HashMap<_, _> = credentials
            .iter()
            .filter(|c| c.provider == PROVIDER && !c.disabled)
            .map(|c| (c.id.as_str(), c))
            .collect();
        let mut catalogs = self.catalogs.write().unwrap_or_else(PoisonError::into_inner);
        catalogs
            .accounts
            .retain(|id, account| active.get(id.as_str()).is_some_and(|c| account.login == login(c)));
        let now = Instant::now();
        let due = active.into_values().filter(|c| {
            catalogs
                .accounts
                .get(&c.id)
                .is_none_or(|account| account.next <= now || account.access != access(c))
        });
        let jobs: Vec<_> = due
            .map(|c| (c.clone(), self.target(c, "/models"), self.client(c, cfg)))
            .collect();
        let state = self.catalogs.clone();
        async move {
            stream::iter(jobs)
                .for_each_concurrent(4, |(credential, target, client)| {
                    let state = &state;
                    async move {
                        // The token can expire while other accounts are being fetched.
                        if expiration(&credential).is_some_and(|expiry| expiry <= chrono::Utc::now()) {
                            return;
                        }
                        let models = match target {
                            Ok((url, token)) => models::fetch(client, url, token).await,
                            Err(_) => None,
                        };
                        state
                            .write()
                            .unwrap_or_else(PoisonError::into_inner)
                            .update(&credential, models, interval);
                    }
                })
                .await;
            let next = state
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .accounts
                .values()
                .map(|a| a.next)
                // Only expired tokens can still be overdue. Renewal wakes the watcher.
                .filter(|deadline| *deadline > now)
                .min();
            match next {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending().await,
            }
        }
    }
}
