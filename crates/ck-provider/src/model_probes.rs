//! Background model discovery for provider credentials.
//! Each credential refreshes on its own schedule or when its credential or proxy changes.
//! Until a probe succeeds, the registry keeps the built-in list or the last good answer.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::antigravity_request::BASE_URL_DAILY;
use crate::credential::{AccountId, Credential};
use crate::proxy::Proxy;
use crate::registry::dynamic::{ProbedModels, is_api_key, set_probed_models};
use ck_config::Config;
use sha2::{Digest, Sha256};
use tokio::sync::Notify;
use tokio::time::Instant;

#[path = "antigravity_models.rs"]
mod antigravity;
mod discovery;
pub(crate) mod key_lists;

use key_lists::Directory;

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const CACHE_TTL: Duration = Duration::from_secs(300);
const FAILURE_TTL: Duration = Duration::from_secs(60);
const FAST_RETRIES: u8 = 3;

// A cache hit after a token renewal must not postpone the next refresh.
type Answer = Result<(Arc<ProbedModels>, Instant), ProbeError>;
type TokenHash = [u8; 32];
#[derive(Clone, PartialEq, Eq, Hash)]
struct ProbeKey {
    account: u64,
    base: String,
    proxy: String,
}

impl ProbeKey {
    fn new(credential: &Credential, proxy: &str, account: u64) -> Self {
        Self {
            account,
            base: Directory::for_key(credential).map_or_else(|| base_url(credential), |d| d.base.to_owned()),
            proxy: proxy.to_owned(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeError {
    Http(u16),
    Request,
    Body,
    InvalidList,
    NoReadableEntries,
    Pagination,
    Timeout,
    MissingToken,
}

type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// A rejected probe applies only to the access token it used.
type Shared = Result<Answer, (TokenHash, ProbeError)>;

/// Probe results and in-flight requests scoped by account, base URL and proxy.
struct Capabilities {
    clock: Clock,
    timeout: Duration,
    cache: Mutex<HashMap<ProbeKey, (Answer, Instant)>>,
    failures: Mutex<HashMap<(ProbeKey, TokenHash), (ProbeError, Instant)>>,
    flights: Mutex<HashMap<ProbeKey, Arc<tokio::sync::OnceCell<Shared>>>>,
    #[cfg(test)]
    in_flight: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    key_base: Option<String>,
}

impl Default for Capabilities {
    fn default() -> Self {
        Self::new(Arc::new(Instant::now))
    }
}

impl Capabilities {
    fn new(clock: Clock) -> Self {
        Self {
            clock,
            timeout: PROBE_TIMEOUT,
            cache: Mutex::default(),
            failures: Mutex::default(),
            flights: Mutex::default(),
            #[cfg(test)]
            in_flight: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            key_base: None,
        }
    }

    fn now(&self) -> Instant {
        (self.clock)()
    }

    fn purge(&self, now: Instant) {
        lock(&self.cache).retain(|_, (_, expires)| now < *expires);
        lock(&self.failures).retain(|_, (_, expires)| now < *expires);
    }

    fn cached(&self, key: &ProbeKey, now: Instant) -> Option<Answer> {
        lock(&self.cache)
            .get(key)
            .filter(|(_, expires)| now < *expires)
            .map(|(answer, _)| answer.clone())
    }

    fn rejected(&self, key: &(ProbeKey, TokenHash), now: Instant) -> Option<ProbeError> {
        lock(&self.failures)
            .get(key)
            .filter(|(_, expires)| now < *expires)
            .map(|(error, _)| *error)
    }

    async fn fetch(&self, client: &wreq::Client, credential: &Credential, cfg: &Config, key: ProbeKey) -> Answer {
        let directory = Directory::for_key(credential);
        let token = directory
            .map(|d| d.key(credential))
            .or_else(|| credential.str("access_token"))
            .unwrap_or_default()
            .trim();
        if token.is_empty() && !directory.is_some_and(|d| d.relay) {
            return Err(ProbeError::MissingToken);
        }
        let token_hash = Sha256::digest(token.as_bytes()).into();
        let failure_key = (key.clone(), token_hash);
        loop {
            let now = self.now();
            if let Some(error) = self.rejected(&failure_key, now) {
                return Err(error);
            }
            if let Some(answer) = self.cached(&key, now) {
                return answer;
            }
            #[cfg(test)]
            self.in_flight.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let flight = lock(&self.flights).entry(key.clone()).or_default().clone();
            let result = flight
                .get_or_init(|| async {
                    let result = self.lead(client, &failure_key, credential, cfg, token).await;
                    lock(&self.flights).remove(&key);
                    result
                })
                .await;
            #[cfg(test)]
            self.in_flight.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            match result {
                Ok(answer) => return answer.clone(),
                Err((probed, error)) if *probed == token_hash => return Err(*error),
                // A newer token can try again if the probe used an older one.
                Err(_) => continue,
            }
        }
    }

    async fn lead(
        &self,
        client: &wreq::Client,
        failure_key: &(ProbeKey, TokenHash),
        credential: &Credential,
        cfg: &Config,
        token: &str,
    ) -> Shared {
        let (key, token_hash) = failure_key;
        let now = self.now();
        if let Some(error) = self.rejected(failure_key, now) {
            return Err((*token_hash, error));
        }
        if let Some(answer) = self.cached(key, now) {
            return Ok(answer);
        }
        let probe = async {
            if let Some(directory) = Directory::for_key(credential) {
                let base = &key.base;
                #[cfg(test)]
                let base = if directory.relay {
                    base
                } else {
                    self.key_base.as_deref().unwrap_or(base)
                };
                return directory.probe(client, base, token).await;
            }
            match credential.provider.as_str() {
                "codex" => discovery::codex(client, &key.base, credential, cfg).await,
                "xai" => discovery::xai(client, &key.base, credential, token).await,
                _ => antigravity::probe(client, &key.base, token, self.timeout).await,
            }
        };
        let result = tokio::time::timeout(self.timeout, probe)
            .await
            .unwrap_or(Err(ProbeError::Timeout));
        let now = self.now();
        self.purge(now);
        if let Err(error @ ProbeError::Http(401 | 403)) = result {
            lock(&self.failures).insert(failure_key.clone(), (error, now + FAILURE_TTL));
            return Err((*token_hash, error));
        }
        let answer = result.map(|models| (Arc::new(models), now));
        let ttl = if answer.is_ok() { CACHE_TTL } else { FAILURE_TTL };
        lock(&self.cache).insert(key.clone(), (answer.clone(), now + ttl));
        Ok(answer)
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn eligible(c: &Credential) -> bool {
    c.provider == "antigravity"
        || (matches!(c.provider.as_str(), "codex" | "xai") && !is_api_key(c))
        || Directory::for_key(c).is_some()
}

fn base_url(credential: &Credential) -> String {
    [
        credential.attributes.get("base_url").map(String::as_str),
        credential.str("base_url"),
    ]
    .into_iter()
    .flatten()
    .map(|url| url.trim().trim_end_matches('/'))
    .find(|url| !url.is_empty())
    .unwrap_or(match credential.provider.as_str() {
        "claude" => crate::claude::DEFAULT_BASE_URL,
        "gemini" => crate::gemini::DEFAULT_BASE_URL,
        "codex" => crate::codex::DEFAULT_BASE_URL,
        "xai" => crate::xai_auth::DEFAULT_API_BASE_URL,
        "meta" => crate::meta_auth::DEFAULT_API_BASE_URL,
        _ => BASE_URL_DAILY,
    })
    .to_owned()
}

struct Registration {
    provider: String,
    relay: bool,
    account: AccountId,
    // A new account must not read the old account's cached probe for this credential ID.
    generation: u64,
    revision: u64,
    proxy: String,
    ticket: u64,
    // No deadline while a probe is in flight.
    due: Option<Instant>,
    retries: u8,
    warned: bool,
}

pub struct Probes {
    interval: Duration,
    completed: Notify,
    capabilities: Capabilities,
    seen: Mutex<HashMap<String, Registration>>,
    next: std::sync::atomic::AtomicU64,
}

impl Probes {
    pub fn new(interval: Duration) -> Self {
        Self {
            interval,
            completed: Notify::new(),
            capabilities: Capabilities::default(),
            seen: Mutex::default(),
            next: Default::default(),
        }
    }

    /// A probe that finishes while the watcher sleeps can bring the next refresh forward.
    pub async fn refresh_due(&self, credentials: &[Arc<Credential>]) {
        loop {
            let next = {
                let seen = lock(&self.seen);
                credentials
                    .iter()
                    .filter(|c| !c.disabled)
                    .filter_map(|c| seen.get(&c.id)?.due)
                    .min()
            };
            let Some(deadline) = next else {
                self.completed.notified().await;
                continue;
            };
            tokio::select! {
                () = tokio::time::sleep_until(deadline) => return,
                () = self.completed.notified() => (),
            }
        }
    }

    /// Probe new, changed or due credentials and drop answers for removed credentials.
    pub fn registered(
        self: &Arc<Self>,
        executors: &crate::Executors,
        credentials: &[Arc<Credential>],
        cfg: &Arc<Config>,
    ) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let present: HashSet<&str> = credentials
            .iter()
            .filter(|c| eligible(c))
            .map(|c| c.id.as_str())
            .collect();
        let mut seen = lock(&self.seen);
        seen.retain(|id, _| {
            let keep = present.contains(id.as_str());
            if !keep {
                set_probed_models(id, None);
            }
            keep
        });
        for credential in credentials {
            if credential.disabled || !present.contains(credential.id.as_str()) {
                continue;
            }
            let proxy_url = Proxy::effective_url(credential, cfg);
            let previous = seen.get(&credential.id).filter(|r| r.provider == credential.provider);
            let unchanged = previous.filter(|r| r.revision == credential.revision && r.proxy == proxy_url);
            if unchanged.is_some_and(|r| r.due.is_none_or(|due| due > self.capabilities.now())) {
                continue;
            }
            let retries = unchanged.map_or(0, |r| r.retries);
            let warned = previous.is_some_and(|r| r.warned);
            let ticket = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let account = AccountId::of(credential);
            let generation = previous
                .filter(|r| r.account.same(&account))
                .map_or(ticket, |r| r.generation);
            let key = ProbeKey::new(credential, &proxy_url, generation);
            let proxy = Proxy::parse(&proxy_url);
            let client = match credential.provider.as_str() {
                "gemini" => executors.google.gemini.client(credential, cfg),
                "codex" if !is_api_key(credential) => executors.codex.transport.for_url(
                    &key.base,
                    &proxy,
                    cfg.codex_keep_alive(),
                    cfg.tls_handshake_timeout(),
                ),
                "xai" => executors.openai.xai.clients.for_credential(credential, cfg),
                _ => executors.google.antigravity.plain.get(&proxy),
            };
            seen.insert(
                credential.id.clone(),
                Registration {
                    provider: credential.provider.clone(),
                    relay: Directory::for_key(credential).is_some_and(|d| d.relay),
                    account,
                    generation,
                    revision: credential.revision,
                    proxy: proxy_url,
                    ticket,
                    due: None,
                    retries,
                    warned,
                },
            );
            let (probes, credential, cfg) = (self.clone(), credential.clone(), cfg.clone());
            runtime.spawn(async move {
                let answer = probes.capabilities.fetch(&client, &credential, &cfg, key).await;
                probes.finish(&credential.id, ticket, answer);
            });
        }
    }

    fn finish(&self, id: &str, ticket: u64, answer: Answer) {
        // Keep the ticket check and publication together so an old answer cannot win.
        let mut seen = lock(&self.seen);
        let Some(r) = seen.get_mut(id).filter(|r| r.ticket == ticket) else {
            return;
        };
        let due = match answer {
            Ok((answer, received)) => {
                set_probed_models(id, Some((r.account.clone(), answer)));
                r.warned = false;
                r.retries = 0;
                received + self.interval
            }
            Err(error) => {
                if !r.warned {
                    let message = if r.relay {
                        "model probe failed; name the models in the group"
                    } else {
                        "model probe failed"
                    };
                    tracing::warn!(provider = %r.provider, credential = %id, ?error, "{message}");
                    r.warned = true;
                }
                let delay = if r.retries < FAST_RETRIES {
                    r.retries += 1;
                    FAILURE_TTL
                } else {
                    self.interval
                };
                self.capabilities.now() + delay
            }
        };
        r.due = Some(due);
        self.completed.notify_one();
    }
}

#[cfg(test)]
mod tests;
