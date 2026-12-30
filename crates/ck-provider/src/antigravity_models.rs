//! Account model availability and web search support come from the same probe.
//! A new credential revision or proxy can probe again once the cached result expires.
//! Until a probe succeeds, the registry keeps the built-in list or the last good answer.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::antigravity_request::BASE_URL_DAILY;
use crate::credential::{AccountId, Credential};
use crate::gostr::{GoStr, trim_space};
use crate::json::{self as gj, Kind};
use crate::registry::dynamic::{AntigravityModels, set_antigravity_models};
use bytes::Bytes;
use ck_config::Config;
use sha2::{Digest, Sha256};

use crate::proxy::{self, GoClients, GoHeaders, Proxy};

const MODELS_PATH: &str = "/v1internal:fetchAvailableModels";
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const CACHE_TTL: Duration = Duration::from_secs(300);
const FAILURE_TTL: Duration = Duration::from_secs(60);

type Answer = Option<Arc<AntigravityModels>>;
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
            base: base_url(credential),
            proxy: proxy.to_owned(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeError {
    AuthError,
    Transient,
}

type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// A rejected probe applies only to the access token it used.
type Shared = Result<Answer, TokenHash>;

/// Probe results and in-flight requests scoped by account, base URL and proxy.
struct Capabilities {
    clock: Clock,
    timeout: Duration,
    cache: Mutex<HashMap<ProbeKey, (Answer, Instant)>>,
    failures: Mutex<HashMap<(ProbeKey, TokenHash), Instant>>,
    flights: Mutex<HashMap<ProbeKey, Arc<tokio::sync::OnceCell<Shared>>>>,
    #[cfg(test)]
    in_flight: std::sync::atomic::AtomicUsize,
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
        }
    }

    fn now(&self) -> Instant {
        (self.clock)()
    }

    fn purge(&self, now: Instant) {
        lock(&self.cache).retain(|_, (_, expires)| now < *expires);
        lock(&self.failures).retain(|_, expires| now < *expires);
    }

    fn cached(&self, key: &ProbeKey, now: Instant) -> Option<Answer> {
        lock(&self.cache)
            .get(key)
            .filter(|(_, expires)| now < *expires)
            .map(|(answer, _)| answer.clone())
    }

    async fn fetch(&self, client: &wreq::Client, credential: &Credential, key: ProbeKey) -> Answer {
        let token = credential
            .str("access_token")
            .map(str::trim)
            .filter(|token| !token.is_empty())?;
        let token_hash = Sha256::digest(token.as_bytes()).into();
        let failure_key = (key.clone(), token_hash);
        loop {
            let now = self.now();
            if lock(&self.failures)
                .get(&failure_key)
                .is_some_and(|expires| now < *expires)
            {
                return None;
            }
            if let Some(answer) = self.cached(&key, now) {
                return answer;
            }
            #[cfg(test)]
            self.in_flight.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let flight = lock(&self.flights).entry(key.clone()).or_default().clone();
            let result = flight
                .get_or_init(|| async {
                    let result = self.lead(client, &failure_key, token).await;
                    lock(&self.flights).remove(&key);
                    result
                })
                .await;
            #[cfg(test)]
            self.in_flight.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            match result {
                Ok(answer) => return answer.clone(),
                Err(probed) if *probed == token_hash => return None,
                // A newer token can try again if the probe used an older one.
                Err(_) => continue,
            }
        }
    }

    async fn lead(&self, client: &wreq::Client, failure_key: &(ProbeKey, TokenHash), token: &str) -> Shared {
        let (key, token_hash) = failure_key;
        let now = self.now();
        if lock(&self.failures)
            .get(failure_key)
            .is_some_and(|expires| now < *expires)
        {
            return Err(*token_hash);
        }
        if let Some(answer) = self.cached(key, now) {
            return Ok(answer);
        }
        let result = tokio::time::timeout(self.timeout, probe(client, &key.base, token, self.timeout))
            .await
            .unwrap_or(Err(ProbeError::Transient));
        self.purge(self.now());
        if let Err(status) = result {
            tracing::debug!(?status, "antigravity: model probe failed");
            if status == ProbeError::AuthError {
                lock(&self.failures).insert(failure_key.clone(), self.now() + FAILURE_TTL);
                return Err(*token_hash);
            }
        }
        let answer = result.ok().map(Arc::new);
        let ttl = if answer.is_some() { CACHE_TTL } else { FAILURE_TTL };
        lock(&self.cache).insert(key.clone(), (answer.clone(), self.now() + ttl));
        Ok(answer)
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Use the daily endpoint when neither credential field has a usable base URL.
fn base_url(credential: &Credential) -> String {
    [
        credential.attributes.get("base_url").map(String::as_str),
        credential.str("base_url"),
    ]
    .into_iter()
    .flatten()
    .map(|url| url.trim().trim_end_matches('/'))
    .find(|url| !url.is_empty())
    .unwrap_or(BASE_URL_DAILY)
    .to_owned()
}

async fn probe(
    client: &wreq::Client,
    base: &str,
    token: &str,
    timeout: Duration,
) -> Result<AntigravityModels, ProbeError> {
    let mut headers = GoHeaders::new();
    headers.set("Content-Type", "application/json");
    headers.set("Authorization", format!("Bearer {token}"));
    headers.set("User-Agent", crate::antigravity_version::user_agent());
    headers.set("Connection", "close");
    let url = format!("{base}{MODELS_PATH}");
    let body = Some(Bytes::from_static(b"{}"));
    let Ok(answer) = proxy::request(client, wreq::Method::POST, &url, headers, body, Some(timeout)).await else {
        return Err(ProbeError::Transient);
    };
    if matches!(answer.status, 401 | 403) {
        return Err(ProbeError::AuthError);
    }
    let Ok(body) = proxy::read_all(answer.body, usize::MAX, false).await else {
        return Err(ProbeError::Transient);
    };
    if !(200..300).contains(&answer.status) {
        return Err(ProbeError::Transient);
    }
    parse(&body).ok_or(ProbeError::Transient)
}

fn parse(body: &[u8]) -> Option<AntigravityModels> {
    if !gj::std_valid(body) {
        return None;
    }
    let root = gj::parse(body);
    let models = root.get("models");
    if !models.is_object() {
        return None;
    }
    let mut available = HashSet::new();
    let mut populated = false;
    let mut valid = true;
    models.each(|key, value| {
        populated = true;
        valid = value.is_object();
        if valid && value.get("disabled").kind != Kind::True {
            available.insert(key.str().into_owned());
        }
        valid
    });
    if !populated || !valid {
        return None;
    }
    Some(AntigravityModels {
        available,
        web_search: parse_web_search_ids(&root)?,
    })
}

/// Match search hint keys case-insensitively and let the last match win.
fn parse_web_search_ids(root: &gj::Res<'_>) -> Option<HashSet<String>> {
    let mut ids: Vec<Vec<u8>> = Vec::new();
    let mut ok = true;
    root.each(|key, value| {
        if !key.str().go_eq_fold("webSearchModelIds") {
            return true;
        }
        match value.kind {
            Kind::Null => ids.clear(),
            Kind::Json if value.is_array() => {
                ids.clear();
                for item in value.array() {
                    match item.kind {
                        Kind::String => ids.push(item.bytes().into_owned()),
                        Kind::Null => ids.push(Vec::new()),
                        _ => ok = false,
                    }
                }
            }
            _ => ok = false,
        }
        true
    });
    ok.then(|| {
        ids.iter()
            .map(|id| String::from_utf8_lossy(trim_space(id)).go_lower())
            .filter(|id| !id.is_empty())
            .collect()
    })
}

struct Registration {
    account: AccountId,
    // A new account must not read the old account's cached probe for this credential ID.
    generation: u64,
    revision: u64,
    proxy: String,
    ticket: u64,
}

#[derive(Default)]
pub(crate) struct Probes {
    capabilities: Capabilities,
    seen: Mutex<HashMap<String, Registration>>,
    next: std::sync::atomic::AtomicU64,
}

impl Probes {
    /// Probe new or changed credentials in the background and drop answers for removed credentials.
    pub(crate) fn registered(self: &Arc<Self>, clients: &GoClients, credentials: &[Arc<Credential>], cfg: &Config) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let present: HashSet<&str> = credentials
            .iter()
            .filter(|c| c.provider == crate::antigravity::PROVIDER)
            .map(|c| c.id.as_str())
            .collect();
        let mut seen = lock(&self.seen);
        seen.retain(|id, _| {
            let keep = present.contains(id.as_str());
            if !keep {
                set_antigravity_models(id, None);
            }
            keep
        });
        for credential in credentials {
            if credential.provider != crate::antigravity::PROVIDER || credential.disabled {
                continue;
            }
            let proxy_url = Proxy::effective_url(credential, cfg);
            let previous = seen.get(&credential.id);
            if previous.is_some_and(|r| r.revision == credential.revision && r.proxy == proxy_url) {
                continue;
            }
            let ticket = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let account = AccountId::of(credential);
            let generation = previous
                .filter(|r| r.account.same(&account))
                .map_or(ticket, |r| r.generation);
            let key = ProbeKey::new(credential, &proxy_url, generation);
            let client = clients.get(&Proxy::parse(&proxy_url));
            seen.insert(
                credential.id.clone(),
                Registration {
                    account: account.clone(),
                    generation,
                    revision: credential.revision,
                    proxy: proxy_url,
                    ticket,
                },
            );
            let (probes, credential) = (self.clone(), credential.clone());
            runtime.spawn(async move {
                let Some(answer) = probes.capabilities.fetch(&client, &credential, key).await else {
                    return;
                };
                // Keep this check and the publication together so an old answer cannot win.
                let seen = lock(&probes.seen);
                if seen.get(&credential.id).is_some_and(|r| r.ticket == ticket) {
                    set_antigravity_models(&credential.id, Some((account, answer)));
                }
            });
        }
    }
}

#[cfg(test)]
#[path = "antigravity_models_tests.rs"]
mod tests;
