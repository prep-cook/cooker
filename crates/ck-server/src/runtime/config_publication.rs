// The routing policy is ck-data-control's selector and ck-quota's upstream rules, installed
// with the configuration view by `DataControl::configure`; its per-account part is
// ck-provider's `Rules`, held by the credential store.
//! Runtime configuration publication: the installed view, its ordered fan-out to runtime
//! consumers, and the coherent snapshot a request is served from.

use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};

use ck_config::Config;
use ck_data_control::View;
use ck_provider::candidate::Rules;
use ck_provider::credential::Credential;
use ck_provider::registry::dynamic::Registry;

use super::state::Runtime;
use crate::inference::model_router::BenchmarkCatalog;

/// The config view and credential epoch a registry was built from.
pub(crate) type RegistryCache = (Arc<Config>, (u64, u64, u64, u64), Arc<Registry>);

/// One runtime configuration publication: the installed view and its place in
/// publication order.
pub struct ConfigChange {
    pub sequence: u64,
    pub config: Arc<Config>,
}

/// A runtime consumer's subscription: the view current at registration, then every
/// later publication in order, each with its own view. Consumers act on these views,
/// never on [`Runtime::config`].
pub struct ConfigChanges {
    current: Arc<ConfigChange>,
    receiver: tokio::sync::mpsc::UnboundedReceiver<Arc<ConfigChange>>,
}

impl ConfigChanges {
    /// The last view delivered to this subscriber (initially the registration view).
    pub fn current(&self) -> &Arc<ConfigChange> {
        &self.current
    }

    /// The next publication, in order; `None` once the runtime is gone.
    pub async fn next(&mut self) -> Option<Arc<ConfigChange>> {
        let change = self.receiver.recv().await?;
        self.current = change.clone();
        Some(change)
    }

    /// The next publication if one is already delivered, in order.
    pub fn try_next(&mut self) -> Option<Arc<ConfigChange>> {
        let change = self.receiver.try_recv().ok()?;
        self.current = change.clone();
        Some(change)
    }
}

/// Lossless, ordered fan-out: one unbounded queue per subscriber, pruned when its
/// receiver is dropped. Registration and delivery share this lock.
// ponytail: no hard bound. A queue holds the publications made while its consumer is
// busy; consumers keep receiving during slow work, and each commit takes a full image
// save. Upgrade path: per-subscriber capacity with commit admission waiting, outside
// the owner's locks, for a full subscriber.
pub(crate) struct ConfigFanout {
    latest: Arc<ConfigChange>,
    /// The view a service install placed, announced by the owner's notification.
    installed: Option<Arc<Config>>,
    subscribers: Vec<tokio::sync::mpsc::UnboundedSender<Arc<ConfigChange>>>,
}

impl ConfigFanout {
    pub(crate) fn new(config: Arc<Config>) -> Self {
        Self {
            latest: Arc::new(ConfigChange { sequence: 0, config }),
            installed: None,
            subscribers: Vec::new(),
        }
    }
}

/// `oauth.providers.antigravity.signature-cache-enabled` (default true) and
/// `.signature-bypass-strict` (default false) into the translators' process-wide flags,
/// at startup and on every publication.
pub(crate) fn apply_signature_cache_config(config: &Config) {
    let flag = |key: &str| config.document["oauth"]["providers"]["antigravity"][key].as_bool();
    ck_provider::xlate::set_antigravity_signature_cache_config(
        flag("signature-cache-enabled").unwrap_or(true),
        flag("signature-bypass-strict").unwrap_or(false),
    );
}

fn unsupported_profiler(config: &Config) -> bool {
    !cfg!(feature = "pprof") && config.document["observability"]["pprof"]["enable"].as_bool() == Some(true)
}

/// Report problems with the startup configuration or a new configuration being installed.
pub(crate) fn warn_problems(config: &Config, previous: Option<&Config>, credentials: &[Arc<Credential>]) {
    if unsupported_profiler(config) && !previous.is_some_and(unsupported_profiler) {
        tracing::warn!(
            "observability.pprof.enable is on, but this build lacks the profiler (cargo feature `pprof`); no debug listener is opened"
        );
    }
    for warning in &config.routing.warnings {
        tracing::warn!("{warning}");
    }
    for problem in ck_provider::candidate::problems(config, credentials) {
        tracing::warn!("{problem}");
    }
}

impl Runtime {
    /// The config snapshot to use for one whole request.
    pub fn config(&self) -> Arc<Config> {
        self.control.config()
    }

    /// Callers that apply other state before publishing check this first.
    pub(crate) fn accepts_config(config: &Config) -> bool {
        if let Err(error) = ck_provider::payload::Rules::validate_config(config) {
            tracing::warn!("rejected invalid payload rules: {error}");
            return false;
        }
        match ck_config::validate_catalog_sources(config.document.get("models")) {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!("rejected invalid model catalog sources: {error}");
                false
            }
        }
    }

    /// The sequence of `config` while it is the current one. It waits for the lock, which is
    /// only held to register a subscriber or to deliver a publication: skipping an observation
    /// instead would lose the first request's, when startup work subscribes.
    pub(crate) fn observed_config_generation(&self, config: &Arc<Config>) -> Option<u64> {
        let fanout = self.config_changes.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::ptr_eq(config, &fanout.latest.config).then_some(fanout.latest.sequence)
    }

    /// The current configuration view and, in order, every later publication with
    /// its own view. Registration and publication share one lock, so no change falls
    /// between the initial view and the first delivery.
    pub fn subscribe_config(&self) -> ConfigChanges {
        let mut fanout = self.config_changes.lock().unwrap_or_else(PoisonError::into_inner);
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        fanout.subscribers.push(sender);
        ConfigChanges {
            current: fanout.latest.clone(),
            receiver,
        }
    }

    /// Delivers one publication to every live subscriber, in publication order.
    fn notify_config(&self, config: Arc<Config>) {
        self.model_updater.configure(config.catalog_sources());
        // The installed generation's ordinary success notification activates its AA
        // source. While a required installer failure withholds it, the replacement
        // stays inactive even though the runtime view already advanced.
        self.aa_benchmarks.activate();
        let mut fanout = self.config_changes.lock().unwrap_or_else(PoisonError::into_inner);
        let change = Arc::new(ConfigChange {
            sequence: fanout.latest.sequence + 1,
            config,
        });
        fanout.latest = change.clone();
        fanout.subscribers.retain(|sender| sender.send(change.clone()).is_ok());
    }

    /// Replaces standalone configuration and its derived provider rules and routing.
    /// Once Management binds a persistent owner this volatile port returns false,
    /// without effects: submit a configuration command to that owner instead.
    /// Requests already running retain their snapshot.
    pub fn publish_config(&self, config: Config) -> bool {
        self.install_config(config, false, |config, rules| self.store.install_config(config, rules))
    }

    pub(crate) fn bind_configuration(&self, install: impl FnOnce()) {
        struct Binding<'a> {
            runtime: &'a Runtime,
            previous: bool,
            installed: bool,
        }
        impl Drop for Binding<'_> {
            fn drop(&mut self) {
                if !self.installed {
                    let _commit = self
                        .runtime
                        .config_commit
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    self.runtime.managed_config.store(self.previous, Ordering::Release);
                }
            }
        }
        let previous = {
            // Fence volatile ports before initial installation, but undo binding
            // if the required adapter unwinds during registration.
            let _commit = self.config_commit.lock().unwrap_or_else(PoisonError::into_inner);
            self.managed_config.swap(true, Ordering::AcqRel)
        };
        let mut binding = Binding {
            runtime: self,
            previous,
            installed: false,
        };
        install();
        binding.installed = true;
    }

    pub(crate) fn install_service_configuration(
        &self,
        config: Config,
        reconcile: Option<impl FnOnce(Arc<Config>, Arc<Rules>)>,
    ) -> bool {
        self.install_config(config, true, |config, rules| match reconcile {
            Some(reconcile) => reconcile(config, rules),
            None => self.store.install_config(config, rules),
        })
    }

    fn install_config(&self, config: Config, service: bool, publish: impl FnOnce(Arc<Config>, Arc<Rules>)) -> bool {
        let commit = self.config_commit.lock().unwrap_or_else(PoisonError::into_inner);
        if !service && self.managed_config.load(Ordering::Acquire) {
            return false;
        }
        if !Self::accepts_config(&config) {
            return false;
        }
        let previous = self.config();
        warn_problems(&config, Some(&previous), &self.store.snapshot());
        apply_signature_cache_config(&config);
        let relay_changed = crate::aistudio_relay::relay_keys(&previous) != crate::aistudio_relay::relay_keys(&config);
        let rules = Arc::new(Rules::new(&config.routing, &config));
        let config = Arc::new(config);
        // The persistent owner's projection publishes policy and credentials together;
        // the standalone publisher only changes the policy of its existing credential set.
        // Registration and revocation are serialized by config_commit. Remove the
        // stale runtime credentials before the new relay policy becomes visible.
        if relay_changed {
            self.executors.google.aistudio.relay.stop();
        }
        let observation = self.observation.get();
        if let Some(owner) = observation.filter(|owner| !owner.enabled(&config)) {
            owner.configure(&config);
        }
        publish(config.clone(), rules);
        if let Some(owner) = observation.filter(|owner| owner.enabled(&config)) {
            owner.configure(&config);
        }
        self.aa_benchmarks.configure(&config);
        self.store.clear_disabled_cooldowns();
        #[cfg(test)]
        crate::testing::installation_effects::run(
            &config.auth_dir,
            crate::testing::installation_effects::Stage::RuntimeDerivedTail,
        )
        .expect("private derived-install fault");
        self.store.set_save_cooldowns(config.routing.save_cooldown_status);
        if service {
            // Announced only by the owner's ordinary notification, after every
            // required adapter installed this commit.
            self.config_changes
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .installed = Some(config);
        } else {
            self.notify_config(config);
        }
        drop(commit);
        true
    }

    /// The owner's ordinary notification for a committed view: delivers the view
    /// that commit's service install placed.
    pub(crate) fn service_configuration_installed(&self) {
        let _commit = self.config_commit.lock().unwrap_or_else(PoisonError::into_inner);
        let installed = self
            .config_changes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .installed
            .take();
        if let Some(config) = installed {
            self.notify_config(config);
        }
    }

    /// A coherent view (config and key map) and provider-rules pair for the entire request.
    pub fn request_snapshot(&self) -> (Arc<View>, Arc<Rules>) {
        let rules = self.store.rules.read().unwrap_or_else(PoisonError::into_inner);
        (self.control.view(), rules.clone())
    }

    /// The model registry for the current config and credential set. Rebuilt only when
    /// either changed, so it is always derived, never separately maintained.
    pub fn registry(&self) -> Arc<Registry> {
        let snapshot = self.routing_snapshot();
        self.registry_for(snapshot.view.config(), snapshot.epoch, &snapshot.credentials)
    }

    pub(crate) fn routing_snapshot(&self) -> RoutingSnapshot {
        self.store.with_epoch(|epoch, credentials| {
            // Pin benchmarks before releasing the rule/view fence. Refresh cannot
            // commit a newer config's catalog while these rules are still installed.
            let rules = self.store.rules.read().unwrap_or_else(PoisonError::into_inner);
            RoutingSnapshot {
                view: self.control.view(),
                rules: rules.clone(),
                epoch,
                credentials: credentials.clone(),
                benchmarks: self.aa_benchmarks.snapshot(),
            }
        })
    }

    /// The request's config and the same credential snapshot its initial route uses.
    /// Cache only the installed view over the current credential set.
    pub(crate) fn registry_for(
        &self,
        config: &Arc<Config>,
        epoch: u64,
        credentials: &[Arc<Credential>],
    ) -> Arc<Registry> {
        // A refreshed static catalog re-registers every credential (Go's model refresh
        // callback), so the catalog generation is part of the key.
        let catalogs = self.executors.devices.copilot.catalogs();
        let generation = (
            epoch,
            ck_provider::registry::catalog_generation(),
            ck_provider::registry::dynamic::capabilities_generation(),
            catalogs.generation(),
        );
        let mut cache = self.registry.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((cfg, g, registry)) = cache.as_ref()
            && Arc::ptr_eq(cfg, config)
            && *g == generation
        {
            return registry.clone();
        }
        let registry = Arc::new(Registry::with_catalogs(config, credentials, &catalogs));
        if Arc::ptr_eq(config, &self.config()) && epoch == self.store.epoch() {
            *cache = Some((config.clone(), generation, registry.clone()));
        }
        registry
    }
}

#[derive(Clone)]
pub(crate) struct RoutingSnapshot {
    pub(crate) view: Arc<View>,
    pub(crate) rules: Arc<Rules>,
    pub(crate) epoch: u64,
    pub(crate) credentials: Arc<Vec<Arc<Credential>>>,
    pub(crate) benchmarks: Option<Arc<BenchmarkCatalog>>,
}

#[cfg(test)]
#[path = "config_publication_tests.rs"]
mod tests;
