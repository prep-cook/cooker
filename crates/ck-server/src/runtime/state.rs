// `Runtime` is the service state every route shares. It holds the handles of the modules that
// own the domain rules (data control and admission in ck-data-control, quota in ck-quota,
// providers in ck-provider, streams in ck-stream) plus the service-owned tasks and the shutdown
// order. Selection, leases and outcomes are ck-data-control's `Selector` and `crate::flow`'s
// lease. The configuration publication (`config_publication`) and the credential store
// (`credential_store`) own their fields below; the credential refresh and OAuth callbacks add
// their own fields and `impl Runtime` blocks.
//! Axum-independent runtime: the module handles, the credentials and route registry a
//! request is served from, and the service-owned tasks with their shutdown order.

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use ck_config::Config;
use ck_data_control::DataControl;
use ck_provider::candidate::Rules;
use ck_provider::claude::{ClaudeExecutor, DEFAULT_BASE_URL};
use ck_provider::codex::CodexExecutor;
use ck_provider::credential::Credential;
use ck_provider::executors::Executors;
use ck_provider::registry::dynamic::{self, Spec, Suspension};
use ck_stream::Store;
use tokio_util::task::TaskTracker;

use super::config_publication::{ConfigFanout, RegistryCache, apply_signature_cache_config, warn_problems};
use super::credential_store::{CodexRefreshes, CredentialStore};
use super::model_updater::ModelUpdater;
use super::proactive_refresh::ProactiveRefresh;
use crate::inference::model_router::BenchmarkUpdater;
use crate::inference::responses_state::Responses;
use crate::observability::usage::UsageQueue;
use crate::observability::usage_costs::Costs;
use crate::store::credential_store::CredentialDb;

/// An OAuth provider redirect received on the main listener.
#[derive(Clone)]
pub struct OAuthCallback {
    /// `claude`, `codex`, `antigravity` or `devin`.
    pub provider: &'static str,
    pub state: String,
    pub code: String,
    pub error: String,
}

impl std::fmt::Debug for OAuthCallback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthCallback")
            .field("provider", &self.provider)
            .field("state", &self.state)
            .field("code", &ck_provider::redact::MASK)
            .field("error", &self.error)
            .finish()
    }
}

/// What became of a provider callback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OAuthDelivery {
    Delivered,
    /// The login took an earlier callback and is still working on it; this one is dropped.
    Answered,
    /// No login with that state is pending, or the callback could not be recorded.
    NotPending,
    /// The state belongs to a Sign in with ChatGPT binding, which takes its callback
    /// only through the Management API (Go `ErrSIWCCallbackRequiresV8`).
    RequiresV8,
}

/// Hands a callback to a pending management login (Go
/// `WriteOAuthCallbackFileForPendingSession`).
pub type OAuthCallbackSink = Arc<dyn Fn(&OAuthCallback) -> OAuthDelivery + Send + Sync>;

pub struct Runtime {
    pub(crate) observation: std::sync::OnceLock<Arc<crate::observability::capture::dispatcher::Dispatcher>>,
    pub(crate) control: Arc<DataControl>,
    /// The process stream store every request and attempt writes through.
    pub(crate) streams: Arc<Store>,
    pub(crate) responses: Arc<Responses>,
    pub(crate) continuation: ck_data_control::continuation::Learned,
    pub(crate) stream_resumes: crate::flow::resume::Registry,
    /// Ends the committed HTTP responses still running when the shutdown's limit is over, and
    /// with it [`Self::response_shutdown`], its child.
    pub(crate) response_cut: tokio_util::sync::CancellationToken,
    /// Stop background responses before waiting for their finalizers at shutdown.
    pub(crate) response_shutdown: tokio_util::sync::CancellationToken,
    /// Runtime-only relay credentials stop accepting at listener drain, before HTTP finalizers.
    pub(crate) relay_admission_closed: AtomicBool,
    pub(crate) executors: Executors,
    pub(crate) probe_clients: ck_provider::proxy::GoClients,
    pub(crate) quota_workers: tokio::sync::Semaphore,
    #[cfg(test)]
    pub(crate) quota_reader: std::sync::OnceLock<crate::reported_quota::TestReader>,
    pub(crate) codex_refreshes: CodexRefreshes,
    pub(super) proactive_refresh: ProactiveRefresh,
    oauth_sink: RwLock<Option<OAuthCallbackSink>>,
    usage_queue: Arc<UsageQueue>,
    /// What the requests used and what it costs at list prices.
    pub(crate) costs: Arc<Costs>,
    /// The upstream credentials, their persistence and the installed provider rules.
    pub(crate) store: Arc<CredentialStore>,
    /// The registry derived from the current config and credential generation.
    pub(crate) registry: Mutex<Option<RegistryCache>>,
    /// Service-owned work that outlives a request handler, including finalizers and AA refresh.
    pub(crate) tasks: TaskTracker,
    #[cfg(any(test, feature = "testing"))]
    pub(crate) realtime_fixture: Option<crate::realtime::fixture::Fixture>,
    #[cfg(test)]
    pub(crate) before_dispatch: Mutex<Option<crate::testing::DispatchGate>>,
    #[cfg(test)]
    pub(crate) before_settlement: Mutex<Option<crate::testing::DispatchGate>>,
    /// Every config publication, in order, for runtime consumers ([`Runtime::subscribe_config`]).
    pub(crate) config_changes: Mutex<ConfigFanout>,
    /// Serializes config commits through their install.
    pub(crate) config_commit: Mutex<()>,
    /// Set under config_commit before registering the persistent owner's view.
    pub(crate) managed_config: AtomicBool,
    pub(crate) model_updater: ModelUpdater,
    pub(crate) model_router: crate::inference::model_router::Affinity,
    pub(crate) aa_benchmarks: BenchmarkUpdater,
}

impl Runtime {
    /// The runtime over data control, the process stream store and the credential
    /// database. `credentials` are the stored login files and the configured entries the
    /// assembly synthesized (old `serve`); the client's key never enters them. Data control's
    /// view carries the database's `auth-dir`.
    pub fn new(
        control: Arc<DataControl>,
        streams: Store,
        credentials: Vec<Credential>,
        db: Arc<CredentialDb>,
    ) -> anyhow::Result<Arc<Self>> {
        let config = control.config();
        ck_provider::payload::Rules::validate_config(&config)?;
        // One shared executor set.
        let executors = Executors {
            claude: ClaudeExecutor::new(DEFAULT_BASE_URL)?,
            codex: CodexExecutor::new()?,
            devices: Default::default(),
            openai: Default::default(),
            google: Default::default(),
        };
        let rules = Rules::new(&config.routing, &config);
        let store = CredentialStore::new(credentials, db.clone(), control.clone(), rules);
        warn_problems(&config, None, &store.snapshot());
        apply_signature_cache_config(&config);
        let costs = Costs::load(db.config_store())?;
        store.set_cooldown_backend(db);
        store.set_save_cooldowns(config.routing.save_cooldown_status);
        // Failed attempts publish Go's error events on the RESP `errors` channel.
        let usage_queue = Arc::new(UsageQueue::default());
        let _ = store.error_events.set(usage_queue.clone());
        let _ = store
            .session_closer
            .set(Box::new(executors.credential_session_closer()));
        let response_cut = tokio_util::sync::CancellationToken::new();
        Ok(Arc::new(Runtime {
            observation: Default::default(),
            aa_benchmarks: BenchmarkUpdater::new(&config),
            config_changes: Mutex::new(ConfigFanout::new(config)),
            control,
            responses: Arc::new(Responses::new(streams.limits().header_slots as usize)),
            streams: Arc::new(streams),
            continuation: Default::default(),
            stream_resumes: Default::default(),
            response_shutdown: response_cut.child_token(),
            response_cut,
            relay_admission_closed: AtomicBool::new(false),
            executors,
            probe_clients: ck_provider::proxy::GoClients::new(ck_provider::proxy::Hooks::default()),
            quota_workers: tokio::sync::Semaphore::new(crate::reported_quota::MAX_READINGS),
            #[cfg(test)]
            quota_reader: Default::default(),
            codex_refreshes: CodexRefreshes::default(),
            proactive_refresh: ProactiveRefresh::default(),
            oauth_sink: RwLock::default(),
            usage_queue,
            costs,
            store,
            registry: Mutex::default(),
            tasks: TaskTracker::new(),
            #[cfg(any(test, feature = "testing"))]
            realtime_fixture: None,
            #[cfg(test)]
            before_dispatch: Mutex::default(),
            #[cfg(test)]
            before_settlement: Mutex::default(),
            config_commit: Mutex::default(),
            managed_config: AtomicBool::default(),
            model_updater: ModelUpdater::default(),
            model_router: Default::default(),
        }))
    }

    pub fn store(&self) -> &Arc<CredentialStore> {
        &self.store
    }

    /// The process stream store (old `Runtime::streams`, whose registry wraps it).
    pub fn streams(&self) -> &Store {
        &self.streams
    }

    /// Wires OAuth callback delivery (management owns pending login sessions).
    pub fn set_oauth_callback_sink(&self, sink: Option<OAuthCallbackSink>) {
        *self.oauth_sink.write().unwrap_or_else(PoisonError::into_inner) = sink;
    }

    pub fn deliver_oauth_callback(&self, callback: &OAuthCallback) -> OAuthDelivery {
        let sink = self.oauth_sink.read().unwrap_or_else(PoisonError::into_inner).clone();
        sink.map_or(OAuthDelivery::NotPending, |sink| sink(callback))
    }

    pub fn usage_queue(&self) -> &UsageQueue {
        &self.usage_queue
    }

    pub(crate) fn cooldowns(&self, id: &str) -> Vec<ck_quota::upstream::CooldownState> {
        self.control
            .selector()
            .upstream()
            .cooldowns_of(id, std::time::Instant::now())
    }

    /// The models `provider`'s credentials registered that a listing may show now.
    pub(crate) fn available_by_provider(&self, provider: &str) -> Vec<Arc<Spec>> {
        let snapshot = self.routing_snapshot();
        let config = snapshot.view.config();
        self.registry_for(config, snapshot.epoch, &snapshot.credentials)
            .available_by_provider(provider, self.suspensions(config, &snapshot.credentials))
    }

    /// Each credential's state per model, for one listing of the registry of `config` and
    /// `credentials`: both are read once, the selector's cooldowns on every call.
    pub(crate) fn suspensions<'a>(
        &'a self,
        config: &'a Config,
        credentials: &'a [Arc<Credential>],
    ) -> impl Fn(&str, &str) -> Suspension + 'a {
        let aliases = dynamic::global_aliases(config);
        let credentials: HashMap<_, _> = credentials.iter().map(|c| (c.id.as_str(), c)).collect();
        move |id, model| {
            let Some(credential) = credentials.get(id) else {
                return Suspension::None;
            };
            self.model_suspension(id, &dynamic::selection_model(&aliases, credential, model))
        }
    }

    fn model_suspension(&self, id: &str, key: &str) -> Suspension {
        let cooldowns = self.cooldowns(id);
        if let Some(state) = cooldowns.iter().find(|c| c.model == key && !c.remaining.is_zero()) {
            return match (state.quota, state.status) {
                (true, 429) => Suspension::Quota,
                (quota_exceeded, _) => Suspension::Other { quota_exceeded },
            };
        }
        if cooldowns.iter().any(|c| c.model.is_empty() && !c.remaining.is_zero()) {
            return Suspension::Other { quota_exceeded: false };
        }
        Suspension::None
    }

    /// Reject new preparation and relay registration, and end waiting credential work.
    pub fn begin_credential_shutdown(&self) {
        self.codex_refreshes.admission_closed.cancel();
        self.proactive_refresh.stop();
        self.codex_refreshes.shutdown.cancel();
        let _commit = self
            .config_commit
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.aa_benchmarks.stop();
        self.model_updater.stop();
        self.relay_admission_closed
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.executors.google.aistudio.relay.stop();
    }

    /// Starts the time a shutdown gives the responses in progress: those still running after
    /// `limit` end, and each finalizer settles the usage its upstream reported so far.
    pub fn cut_responses_after(&self, limit: std::time::Duration) {
        let cut = self.response_cut.clone();
        let deadline = tokio::time::Instant::now() + limit;
        tokio::spawn(async move {
            if cut
                .run_until_cancelled(tokio::time::sleep_until(deadline))
                .await
                .is_some()
            {
                tracing::warn!(?limit, "shutdown: ending the responses still in progress");
                cut.cancel();
            }
        });
    }

    /// The first step of shutdown, once the listener stopped accepting: no new
    /// service-owned work starts.
    pub fn begin_shutdown(&self) {
        if let Some(owner) = self.observation.get() {
            owner.stop();
        }
        self.response_shutdown.cancel();
        self.begin_credential_shutdown();
        self.tasks.close();
    }

    /// Shutdown after the listener stopped: no new finalizer starts, every running one
    /// settles and releases its guards, what the requests cost is saved, the credential store
    /// settles its persistence, then the stream store shuts down. The quota writer drains after
    /// this (the assembly layer's `Assembly::shutdown`).
    pub async fn finish_shutdown(self: Arc<Self>) -> anyhow::Result<()> {
        self.begin_shutdown();
        self.model_updater.settled().await;
        self.tasks.wait().await;
        // Nothing is left to cut: ends the timer of `cut_responses_after`.
        self.response_cut.cancel();
        if let Some(owner) = self.observation.get().cloned() {
            tokio::task::spawn_blocking(move || owner.join()).await?;
        }
        self.codex_refreshes.tasks.close();
        self.codex_refreshes.tasks.wait().await;
        let saved = self.costs.finish().await;
        let settled = self.store.finish_shutdown().await;
        let streams = match Arc::try_unwrap(self) {
            Ok(runtime) => match Arc::try_unwrap(runtime.streams) {
                Ok(mut streams) => streams.shutdown(),
                // A response body still reading (a connection the listener let go) keeps
                // its share; the store then closes when that share drops.
                Err(_) => Ok(()),
            },
            Err(_) => Ok(()),
        };
        settled?;
        saved?;
        streams.map_err(|error| anyhow::anyhow!("stream storage shutdown failed: {error}"))
    }
}

#[cfg(test)]
mod debug_tests {
    #[test]
    fn debug_output_holds_no_secret() {
        let callback = super::OAuthCallback {
            provider: "codex",
            state: "state".into(),
            code: "SEKRET".into(),
            error: String::new(),
        };
        let text = format!("{callback:?}");
        assert!(!text.contains("SEKRET"), "{text}");
    }
}
