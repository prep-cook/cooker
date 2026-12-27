//! Runtime-owned Artificial Analysis refresh. Configuration install, shutdown and
//! refresh commits share `config_commit`; HTTP and cache reads never hold it.

use std::future::pending;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, RwLock, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ck_config::Config;
use ck_provider::proxy;
use serde::Deserialize;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::Runtime;

use super::{CACHE_LIMIT, Catalog, File, Model, load};

const DEFAULT_URL: &str = "https://artificialanalysis.ai/api/v2/language/models/free";
const TTL: Duration = Duration::from_secs(24 * 3600);
const RETRY: Duration = Duration::from_secs(3600);
const PAGE_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_PAGES: usize = 50;
const MAX_PAGE_BYTES: usize = 8 << 20;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Source {
    key: String,
    url: String,
    cache: Option<PathBuf>,
}

/// One installed configuration's AA source. Installing a configuration supersedes the
/// running generation immediately, but the replacement only becomes active when that
/// install's ordinary success notification is delivered: while a required installer
/// failure withholds it, nothing may load, fetch or publish for the new generation.
pub(crate) struct Generation {
    source: Source,
    active: bool,
}

impl Source {
    fn from_config(config: &Config) -> Self {
        let aa = &config.document["artificial-analysis"];
        let text = |name| aa[name].as_str().unwrap_or_default().trim();
        let url = text("url");
        let cache = text("cache-file");
        Self {
            key: text("api-key").to_owned(),
            url: if url.is_empty() { DEFAULT_URL } else { url }.to_owned(),
            cache: (!cache.is_empty()).then(|| PathBuf::from(cache)),
        }
    }

    fn fetch_enabled(&self) -> bool {
        !self.key.is_empty() && (!cfg!(test) || self.url != DEFAULT_URL)
    }
}

pub(crate) struct BenchmarkUpdater {
    source: watch::Sender<Arc<Generation>>,
    initial_cache: Option<PathBuf>,
    catalog: RwLock<Option<Arc<Catalog>>>,
    started: AtomicBool,
    stop: CancellationToken,
    #[cfg(test)]
    planned: watch::Sender<Option<Instant>>,
}

impl BenchmarkUpdater {
    pub(crate) fn new(config: &Config) -> Self {
        let source = Source::from_config(config);
        let catalog = source.cache.as_deref().and_then(load).map(Arc::new);
        Self {
            initial_cache: source.cache.clone(),
            // The construction-time configuration is the running view, not a pending install.
            source: watch::Sender::new(Arc::new(Generation { source, active: true })),
            catalog: RwLock::new(catalog),
            started: AtomicBool::new(false),
            stop: CancellationToken::new(),
            #[cfg(test)]
            planned: watch::Sender::new(None),
        }
    }

    // Even an otherwise unchanged reload fences work from the old config generation.
    // The replacement stays inactive until this install's ordinary success notification.
    pub(crate) fn configure(&self, config: &Config) {
        self.source.send_replace(Arc::new(Generation {
            source: Source::from_config(config),
            active: false,
        }));
    }

    // The ordinary success notification activates the generation its install placed.
    pub(crate) fn activate(&self) {
        self.source.send_modify(|generation| {
            if !generation.active {
                *generation = Arc::new(Generation {
                    source: generation.source.clone(),
                    active: true,
                });
            }
        });
    }

    pub(crate) fn stop(&self) {
        self.stop.cancel();
    }

    pub(crate) fn snapshot(&self) -> Option<Arc<Catalog>> {
        self.catalog.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    #[cfg(test)]
    pub(crate) fn planned(&self) -> watch::Receiver<Option<Instant>> {
        self.planned.subscribe()
    }

    #[cfg(test)]
    pub(crate) fn generation(&self) -> Arc<Generation> {
        self.source.borrow().clone()
    }

    fn publish(&self, catalog: Catalog) {
        *self.catalog.write().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(catalog));
    }

    fn current(&self, generation: &Arc<Generation>) -> bool {
        !self.stop.is_cancelled() && Arc::ptr_eq(&self.source.borrow(), generation)
    }
}

impl Drop for BenchmarkUpdater {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Runtime {
    /// Start after the initial configuration owner has installed its view.
    pub fn start_aa_benchmarks(self: &Arc<Self>) {
        let _commit = self.config_commit.lock().unwrap_or_else(PoisonError::into_inner);
        let updater = &self.aa_benchmarks;
        if updater.stop.is_cancelled() || updater.started.swap(true, Ordering::Relaxed) {
            return;
        }
        self.tasks.spawn(run(
            Arc::downgrade(self),
            updater.source.subscribe(),
            updater.stop.clone(),
            updater.initial_cache.clone(),
        ));
    }
}

async fn run(
    runtime: Weak<Runtime>,
    mut changes: watch::Receiver<Arc<Generation>>,
    stop: CancellationToken,
    mut loaded_path: Option<PathBuf>,
) {
    let mut previous: Option<Arc<Generation>> = None;
    let mut deadline = None;
    while !stop.is_cancelled() {
        let generation = changes.borrow_and_update().clone();
        if !generation.active {
            // Installation succeeded neither fully nor observably yet: no cache load,
            // fetch or publication for the pending generation.
            #[cfg(test)]
            if let Some(rt) = runtime.upgrade() {
                rt.aa_benchmarks.planned.send_replace(None);
            }
            tokio::select! {
                biased;
                () = stop.cancelled() => return,
                change = changes.changed() => if change.is_err() { return },
            }
            continue;
        }
        let different = previous.as_ref().is_none_or(|old| old.source != generation.source);
        let changed_url = previous
            .as_ref()
            .is_some_and(|old| old.source.url != generation.source.url);
        if loaded_path != generation.source.cache {
            if !load_cache(&runtime, &generation).await {
                if stop.is_cancelled() {
                    return;
                }
                continue;
            }
            loaded_path.clone_from(&generation.source.cache);
        }
        if different {
            let Some(rt) = runtime.upgrade() else { return };
            deadline = generation.source.fetch_enabled().then(|| {
                let catalog = rt.aa_benchmarks.snapshot();
                let wait = catalog.filter(|_| !changed_url).map_or(Duration::ZERO, |catalog| {
                    TTL.saturating_sub(Duration::from_millis(now_ms().saturating_sub(catalog.fetched_at)))
                });
                Instant::now() + wait
            });
        }
        previous = Some(generation.clone());
        #[cfg(test)]
        if let Some(rt) = runtime.upgrade() {
            rt.aa_benchmarks.planned.send_replace(deadline);
        }
        tokio::select! {
            biased;
            () = stop.cancelled() => return,
            change = changes.changed() => if change.is_ok() { continue } else { return },
            () = wait_until(deadline) => {}
        }
        let result = tokio::select! {
            biased;
            () = stop.cancelled() => return,
            change = changes.changed() => if change.is_ok() { continue } else { return },
            result = fetch(&generation.source) => result,
        };
        if let Some(delay) = finish_round(&runtime, &generation, result).await {
            deadline = Some(Instant::now() + delay);
        }
    }
}

async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) if deadline > Instant::now() => tokio::time::sleep_until(deadline).await,
        Some(_) => {}
        None => pending().await,
    }
}

async fn load_cache(runtime: &Weak<Runtime>, generation: &Arc<Generation>) -> bool {
    let (runtime, generation) = (runtime.clone(), generation.clone());
    tokio::task::spawn_blocking(move || {
        let catalog = generation.source.cache.as_deref().and_then(load);
        let Some(rt) = runtime.upgrade() else { return false };
        let _commit = rt.config_commit.lock().unwrap_or_else(PoisonError::into_inner);
        if !rt.aa_benchmarks.current(&generation) {
            return false;
        }
        if let Some(catalog) = catalog
            && rt
                .aa_benchmarks
                .snapshot()
                .is_none_or(|old| old.fetched_at < catalog.fetched_at)
        {
            rt.aa_benchmarks.publish(catalog);
        }
        true
    })
    .await
    .unwrap_or_else(|_| {
        tracing::warn!("Artificial Analysis cache load task failed");
        true
    })
}

pub(crate) async fn finish_round(
    runtime: &Weak<Runtime>,
    generation: &Arc<Generation>,
    models: Result<Vec<Model>, &'static str>,
) -> Option<Duration> {
    let (runtime, generation) = (runtime.clone(), generation.clone());
    tokio::task::spawn_blocking(move || {
        let fetched = models.and_then(|data| {
            let file = File {
                fetched_at: now_ms(),
                data,
            };
            let catalog = Catalog::new(&file).ok_or("no usable benchmarks")?;
            let bytes = generation.source.cache.as_ref().map(|_| serde_json::to_vec(&file));
            Ok((catalog, bytes))
        });
        let rt = runtime.upgrade()?;
        let _commit = rt.config_commit.lock().unwrap_or_else(PoisonError::into_inner);
        if rt.response_shutdown.is_cancelled() || !rt.aa_benchmarks.current(&generation) {
            return None;
        }
        match fetched {
            Ok((catalog, bytes)) => {
                if let Some((path, bytes)) = generation.source.cache.as_ref().zip(bytes)
                    && !bytes.is_ok_and(|bytes| {
                        bytes.len() as u64 <= CACHE_LIMIT
                            && may_replace(path)
                            && crate::store::credential_store::atomic_write(path, &bytes).is_ok()
                    })
                {
                    tracing::warn!("Artificial Analysis cache not written");
                }
                rt.aa_benchmarks.publish(catalog);
                tracing::info!("Artificial Analysis benchmarks refreshed");
                Some(TTL)
            }
            Err(reason) => {
                tracing::warn!("Artificial Analysis refresh failed ({reason}); keeping the last data");
                Some(RETRY)
            }
        }
    })
    .await
    .unwrap_or_else(|_| {
        tracing::warn!("Artificial Analysis refresh commit task failed");
        Some(RETRY)
    })
}

/// The management API sets the path, so the refresh only creates a `.json` file or
/// replaces an earlier benchmark cache: never the database, a shell file or another program's.
fn may_replace(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension == "json")
        && match std::fs::symlink_metadata(path) {
            Ok(_) => load(path).is_some(),
            Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[derive(Deserialize)]
struct Page {
    data: Vec<Model>,
    pagination: Option<Pagination>,
}

#[derive(Deserialize)]
struct Pagination {
    #[serde(default)]
    has_more: bool,
}

async fn fetch(source: &Source) -> Result<Vec<Model>, &'static str> {
    let base = url::Url::parse(&source.url).map_err(|_| "invalid URL")?;
    if !matches!(base.scheme(), "http" | "https") || !base.username().is_empty() || base.password().is_some() {
        return Err("invalid URL");
    }
    let client = proxy::default_client();
    let mut out = Vec::new();
    let mut remaining = CACHE_LIMIT as usize;
    for page in 1..=MAX_PAGES {
        let mut url = base.clone();
        url.query_pairs_mut().append_pair("page", &page.to_string());
        let limit = remaining.min(MAX_PAGE_BYTES);
        let (page, size) = tokio::time::timeout(PAGE_TIMEOUT, fetch_page(&client, &url, &source.key, limit))
            .await
            .map_err(|_| "page deadline exceeded")??;
        remaining -= size;
        out.extend(page.data);
        if !page.pagination.is_some_and(|p| p.has_more) {
            return Ok(out);
        }
    }
    Err("page limit exceeded")
}

async fn fetch_page(
    client: &wreq::Client,
    url: &url::Url,
    key: &str,
    limit: usize,
) -> Result<(Page, usize), &'static str> {
    let mut headers = proxy::GoHeaders::new();
    headers.set("x-api-key", key);
    // Redirects cannot rebind the retained AA key to another destination.
    let response = proxy::request_once(client, wreq::Method::GET, url.as_str(), headers, None, None)
        .await
        .map_err(|_| "request failed")?;
    if response.status != 200 {
        return Err("unexpected HTTP status");
    }
    let body = proxy::read_all(response.body, limit + 1, false)
        .await
        .map_err(|_| "body read failed")?;
    if body.len() > limit {
        return Err("body limit exceeded");
    }
    let page = serde_json::from_slice(&body).map_err(|_| "unexpected response")?;
    Ok((page, body.len()))
}

#[cfg(test)]
mod tests;
