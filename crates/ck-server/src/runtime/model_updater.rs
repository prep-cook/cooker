// Source: prep-cook/cooker 546ca49d crates/ck-server/src/inference/model_updater.rs
//! Service-owned catalog refresh tasks. The configuration commit lock fences publication,
//! source switches and shutdown; neither reads nor timers hold it.

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use ck_model_catalog::catalog_sources::{Catalog, EMBED};
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::state::Runtime;

const REFRESH_INTERVAL: Duration = Duration::from_secs(3 * 3600);

// The stores are process-wide. Claiming a service lifetime and applying catalog bytes
// share this lock, so a predecessor cannot publish after the handover.
static CURRENT_LIFETIME: Mutex<Option<CancellationToken>> = Mutex::new(None);
// Let cancellation drop the previous manifest reader before polling its successor.
static ANTIGRAVITY_READER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Default)]
pub(crate) struct ModelUpdater {
    shutdown: CancellationToken,
    tasks: TaskTracker,
    running: Mutex<Option<Running>>,
    #[cfg(test)]
    default_sources: Mutex<[Option<String>; 3]>,
}

struct Running {
    runtime: Weak<Runtime>,
    handle: Handle,
    local_model: bool,
    sources: [Source; 3],
}

/// Go `effectiveCatalogSources`: `--local-model` maps only an empty configured source
/// to the internal embedded source. Explicit files and URLs still override it.
fn effective_sources(values: [String; 3], local_model: bool) -> [String; 3] {
    values.map(|value| {
        if local_model && value.is_empty() {
            EMBED.to_owned()
        } else {
            value
        }
    })
}

struct Source {
    value: String,
    pending: bool,
    stop: CancellationToken,
}

impl ModelUpdater {
    pub(crate) fn configure(&self, values: [String; 3]) {
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        if self.shutdown.is_cancelled() {
            return;
        }
        let Some(running) = running.as_mut() else { return };
        let values = effective_sources(values, running.local_model);
        for (catalog, value) in Catalog::ALL.into_iter().zip(values) {
            let source = &mut running.sources[catalog as usize];
            if source.value != value {
                source.stop.cancel();
                *source = self.source(value, false);
                self.spawn_catalog(running, catalog);
            }
        }
    }

    fn source(&self, value: String, lazy: bool) -> Source {
        Source {
            pending: lazy && value.is_empty(),
            value,
            stop: self.shutdown.child_token(),
        }
    }

    fn start(&self, runtime: &Arc<Runtime>, values: [String; 3], local_model: bool) {
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        if running.is_some() || self.shutdown.is_cancelled() {
            return;
        }
        let mut current = CURRENT_LIFETIME.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(previous) = current.replace(self.shutdown.clone()) {
            previous.cancel();
        }
        let [models, codex, devin] = effective_sources(values, local_model);
        let state = Running {
            runtime: Arc::downgrade(runtime),
            handle: Handle::current(),
            local_model,
            sources: [
                self.source(models, false),
                self.source(codex, true),
                self.source(devin, true),
            ],
        };
        for catalog in Catalog::ALL {
            if !state.sources[catalog as usize].pending {
                self.spawn_catalog(&state, catalog);
            }
        }
        let stop = self.shutdown.clone();
        // Subscribe while starting, before the first snapshot of the credential set.
        let mut changes = runtime.store().subscribe();
        let weak = Arc::downgrade(runtime);
        let wake_for_credentials = async move {
            let mut watched = [true; 3];
            loop {
                let Some(rt) = weak.upgrade() else { return };
                changes.borrow_and_update();
                for credential in rt.store().snapshot().iter() {
                    rt.model_updater.wake_provider(&credential.provider, &mut watched);
                }
                drop(rt);
                if !watched.contains(&true) || changes.changed().await.is_err() {
                    return;
                }
            }
        };
        self.tasks.spawn_on(
            async move { stop.run_until_cancelled(wake_for_credentials).await },
            &state.handle,
        );
        *running = Some(state);
    }

    fn wake_provider(&self, provider: &str, watched: &mut [bool; 3]) {
        let (index, catalog) = match provider {
            "codex" => (0, Some(Catalog::Codex)),
            ck_provider::devin::PROVIDER => (1, Some(Catalog::Devin)),
            ck_provider::antigravity::PROVIDER => (2, None),
            _ => return,
        };
        if !std::mem::replace(&mut watched[index], false) {
            return;
        }
        if let Some(catalog) = catalog {
            self.wake(catalog);
        } else {
            let running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(running) = running.as_ref().filter(|_| !self.shutdown.is_cancelled()) {
                let stop = self.shutdown.clone();
                let lifetime = stop.clone();
                self.tasks.spawn_on(
                    run_antigravity(
                        stop,
                        ck_provider::antigravity_version::run(move |version, now| {
                            let _current = CURRENT_LIFETIME.lock().unwrap_or_else(PoisonError::into_inner);
                            if !lifetime.is_cancelled() {
                                ck_provider::antigravity_version::refresh(version, now);
                            }
                        }),
                    ),
                    &running.handle,
                );
            }
        }
    }

    fn wake(&self, catalog: Catalog) {
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(running) = running.as_mut().filter(|_| !self.shutdown.is_cancelled()) {
            let source = &mut running.sources[catalog as usize];
            if std::mem::take(&mut source.pending) {
                self.spawn_catalog(running, catalog);
            }
        }
    }

    fn spawn_catalog(&self, running: &Running, catalog: Catalog) {
        let source = &running.sources[catalog as usize];
        let fetch_source = &source.value;
        #[cfg(test)]
        let defaults = self.default_sources.lock().unwrap_or_else(PoisonError::into_inner);
        #[cfg(test)]
        let fetch_source = if fetch_source.is_empty() {
            defaults[catalog as usize]
                .as_ref()
                .expect("inject a local default catalog source when testing its fetch")
        } else {
            fetch_source
        };
        spawn_catalog(&self.tasks, running, catalog, source, fetch_source.clone());
    }

    pub(crate) fn stop(&self) {
        let _running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        let _current = CURRENT_LIFETIME.lock().unwrap_or_else(PoisonError::into_inner);
        self.shutdown.cancel();
        self.tasks.close();
    }

    pub(crate) async fn settled(&self) {
        self.tasks.wait().await;
    }
}

impl Drop for ModelUpdater {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Runtime {
    /// Start only for the serving runtime, after Management has installed its initial view.
    /// `local_model` uses embedded catalogs for sources left empty throughout this lifetime.
    pub fn start_model_updater(self: &Arc<Self>, local_model: bool) {
        let _commit = self.config_commit.lock().unwrap_or_else(PoisonError::into_inner);
        self.model_updater
            .start(self, self.config().catalog_sources(), local_model);
    }

    pub(crate) fn wake_codex_catalog(&self) {
        self.model_updater.wake(Catalog::Codex);
    }

    pub(crate) fn wake_codex_catalog_for_responses(&self, config: &ck_config::Config, headers: &axum::http::HeaderMap) {
        use ck_provider::wire_codex_client::{Settings, multi_agent_client};
        if multi_agent_client(headers, Settings::from_config(config).optimize_multi_agent_v2) {
            self.wake_codex_catalog();
        }
    }
}

async fn run_antigravity(stop: CancellationToken, reader: impl Future<Output = ()>) {
    tokio::select! {
        biased;
        () = stop.cancelled() => {}
        () = async {
            let _reader = ANTIGRAVITY_READER.lock().await;
            if !stop.is_cancelled() {
                reader.await;
            }
        } => {}
    }
}

fn spawn_catalog(tasks: &TaskTracker, running: &Running, catalog: Catalog, source: &Source, fetch_source: String) {
    let (runtime, value, stop) = (running.runtime.clone(), source.value.clone(), source.stop.clone());
    let local_model = running.local_model;
    tasks.spawn_on(
        async move {
            stop.run_until_cancelled(async {
                refresh(&runtime, catalog, &value, &fetch_source, &stop, local_model).await;
                if value == EMBED {
                    return;
                }
                let start = tokio::time::Instant::now() + REFRESH_INTERVAL;
                let mut ticker = tokio::time::interval_at(start, REFRESH_INTERVAL);
                loop {
                    ticker.tick().await;
                    refresh(&runtime, catalog, &value, &fetch_source, &stop, local_model).await;
                }
            })
            .await;
        },
        &running.handle,
    );
}

async fn refresh(
    runtime: &Weak<Runtime>,
    catalog: Catalog,
    source: &str,
    fetch_source: &str,
    stop: &CancellationToken,
    local_model: bool,
) {
    let Some(data) = catalog.fetch(fetch_source).await else {
        tracing::warn!(?catalog, "model catalog refresh failed; keeping last valid catalog");
        return;
    };
    let Some(rt) = runtime.upgrade() else { return };
    let _commit = rt.config_commit.lock().unwrap_or_else(PoisonError::into_inner);
    let _current = CURRENT_LIFETIME.lock().unwrap_or_else(PoisonError::into_inner);
    // The required installer may have advanced the request view without an ordinary
    // success notification yet. Do not publish for its predecessor in that window.
    if !stop.is_cancelled()
        && effective_sources(rt.config().catalog_sources(), local_model)[catalog as usize] == source
        && catalog.publish(&data).is_err()
    {
        tracing::warn!(?catalog, "model catalog rejected; keeping last valid catalog");
    }
}

#[cfg(test)]
#[path = "model_updater_tests.rs"]
mod tests;
