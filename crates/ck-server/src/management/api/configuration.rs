//! Configuration writes, and the subscription that installs each stored revision in the runtime.
use std::sync::{Arc, Mutex, PoisonError};

use ck_config::{Config, ConfigDocument};

use super::Management;
use crate::net::{listener, safe_mode};
use crate::store::config_store::{CommitError, Committed, ConfigStore};

impl Management {
    /// Serializes Management's adapter work under `disk`. The service command
    /// itself owns persistence, runtime-view installation and ordered dispatch.
    /// Also reports whether a startup-only listener/TLS/proxy setting changed.
    pub(crate) fn commit_with(
        &self,
        write: impl FnOnce(&ConfigStore) -> Result<Committed, CommitError>,
    ) -> Result<(Committed, bool), CommitError> {
        self.config
            .check_reentry()
            .map_err(|error| CommitError::invalid(error.to_string()))?;
        let disk = self.disk.lock().unwrap_or_else(PoisonError::into_inner);
        self.commit_locked(&disk, write)
    }

    /// [`Self::commit_with`] for a caller already holding `disk`.
    fn commit_locked(
        &self,
        _disk: &std::sync::MutexGuard<'_, ()>,
        write: impl FnOnce(&ConfigStore) -> Result<Committed, CommitError>,
    ) -> Result<(Committed, bool), CommitError> {
        let done = write(&self.config)?;
        let restart = startup_changed(&self.startup, &done.config);
        Ok((done, restart))
    }

    /// Edits the config as one document, the way the credential endpoints change it; the caller holds `disk`. `edit`'s own error comes back as `Err(Ok(e))`.
    pub(crate) fn edit_document<E>(
        &self,
        disk: &std::sync::MutexGuard<'_, ()>,
        actor: &str,
        message: &str,
        edit: impl FnOnce(&mut ConfigDocument) -> Result<(), E>,
    ) -> Result<Committed, Result<E, CommitError>> {
        let mut failed = None;
        let done = self.commit_locked(disk, |store| {
            store.edit(actor, message, |json| {
                let invalid = |e: &dyn std::fmt::Display| {
                    crate::store::config_store::CommitError::invalid(format!("config is not YAML: {e}"))
                };
                let yaml = serde_yaml_ng::to_value(&*json).map_err(|e| invalid(&e))?;
                let mut doc = ConfigDocument::from_value(yaml);
                if let Err(e) = edit(&mut doc) {
                    failed = Some(e);
                    return Err(crate::store::config_store::CommitError::invalid("edit refused"));
                }
                *json = serde_json::to_value(ck_config::AsJson(doc.value())).map_err(|e| invalid(&e))?;
                Ok(())
            })
        });
        match (done, failed) {
            (_, Some(e)) => Err(Ok(e)),
            (Ok((done, _)), None) => Ok(done),
            (Err(e), None) => Err(Err(e)),
        }
    }

    /// Required projection adapter invoked by the service before change dispatch.
    /// Never takes Management.disk or submits a command to the active owner gate.
    fn accept_configuration(&self, view: &crate::store::config_store::ConfigurationView, previous: Arc<Config>) {
        let mut cfg = (*view.config).clone();
        self.lock_auth_dir(&mut cfg);
        if cfg != *previous {
            ck_config::config_diff::log(&previous, &cfg);
            if self.access.config_published(&cfg) {
                self.passkeys.ceremonies.end_all();
            }
            crate::observability::logging::configure(&cfg);
            self.rt.usage_queue().configure(self.access.available(), &cfg);
        }
        let committed = view.change == crate::store::config_store::ConfigurationChange::Committed;
        let reconcile = |config: Arc<Config>, rules| self.reconcile(&config, None, Some((config.clone(), rules)));
        // Retry the required adapter even if the full request view already advanced
        // but a later installation effect was interrupted.
        assert!(
            self.rt
                .install_service_configuration(cfg, committed.then_some(reconcile)),
            "validated service configuration must install before acknowledgement"
        );
        if committed {
            self.rt.usage_queue().notify_usage_refresh();
        }
        *self.published.lock().unwrap_or_else(PoisonError::into_inner) = (view.revision, view.digest.clone());
    }

    /// The revision the runtime runs on.
    pub(crate) fn published_rev(&self) -> u64 {
        self.published.lock().unwrap_or_else(PoisonError::into_inner).0
    }

    /// Checks canonical configuration validity for the legacy reload adapter and
    /// supplies the already accepted runtime view. The caller holds `disk`.
    pub(crate) fn stored_config(&self) -> Result<Config, crate::store::config_store::Fault> {
        let loaded = self.config.load()?;
        let published = self.published.lock().unwrap_or_else(PoisonError::into_inner);
        if loaded.rev < published.0 {
            return Err(crate::store::config_store::Fault::new(
                None,
                "stored revision is older than the running revision",
            ));
        }
        // Credential reconciliation is not a configuration publication owner.
        Ok((*self.rt.config()).clone())
    }

    /// Installs the stored configuration and every later revision, and announces each to the runtime.
    pub(super) fn subscribe_configuration(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        let notify_owner = weak.clone();
        let notify = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let installed = notify.clone();
        // Retain the original transition input until this whole adapter completes.
        // Runtime.config can advance before a fallible derived-install tail.
        let progress = Mutex::new(None::<(u64, String, Arc<Config>, bool)>);
        let (installation, notification) = self
            .config
            .install_configuration_and_notify(
                move |view| {
                    if let Some(state) = weak.upgrade() {
                        state.config.pin_configuration_owner(state.clone());
                        let previous = {
                            let mut progress = progress.lock().unwrap_or_else(PoisonError::into_inner);
                            if !progress
                                .as_ref()
                                .is_some_and(|(rev, digest, _, _)| *rev == view.revision && *digest == view.digest)
                            {
                                *progress = Some((view.revision, view.digest.clone(), state.rt.config(), false));
                            }
                            let (_, _, previous, completed) = progress.as_ref().unwrap();
                            if *completed {
                                return Ok(());
                            }
                            previous.clone()
                        };
                        state
                            .rt
                            .bind_configuration(|| state.accept_configuration(&view, previous));
                        progress
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .as_mut()
                            .unwrap()
                            .3 = true;
                        if view.change == crate::store::config_store::ConfigurationChange::Committed {
                            installed.store(true, std::sync::atomic::Ordering::Release);
                        }
                    }
                    Ok(())
                },
                move |view| {
                    // The initial view is announced once its installation succeeded
                    // (registration fails otherwise), so subscribers leave the
                    // pre-binding configuration.
                    let announce = match view.change {
                        crate::store::config_store::ConfigurationChange::Initial => true,
                        crate::store::config_store::ConfigurationChange::Committed => {
                            notify.swap(false, std::sync::atomic::Ordering::AcqRel)
                        }
                    };
                    if announce && let Some(state) = notify_owner.upgrade() {
                        // Runtime observers are ordinary success notifications too:
                        // never announce success while another required adapter failed.
                        state.config.pin_configuration_owner(state.clone());
                        state.rt.service_configuration_installed();
                    }
                    Ok(())
                },
            )
            .expect("validated configuration initial view");
        self.configuration_subscription
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend([installation, notification]);
    }
}

/// Whether a setting the server reads only at startup differs: the listener address (which
/// the first client key can change), TLS, trusted proxies, commercial mode, the realtime
/// socket settings, an example client key where startup found none (the guard against them
/// is installed at startup only), or the configured Tokio worker count when the environment
/// does not override it.
fn startup_changed(before: &Config, after: &Config) -> bool {
    let tls = |c: &Config| c.document.get("server").and_then(|s| s.get("tls")).cloned();
    let commercial = |c: &Config| c.document["server"]["commercial-mode"].as_bool() == Some(true);
    listener::host(before) != listener::host(after)
        || before.port != after.port
        || before.trusted_proxies != after.trusted_proxies
        || tls(before) != tls(after)
        || commercial(before) != commercial(after)
        || before.realtime() != after.realtime()
        || (!safe_mode::guards(before) && safe_mode::guards(after))
        || (std::env::var_os("TOKIO_WORKER_THREADS").is_none()
            && before.document.get("worker-threads") != after.document.get("worker-threads"))
}

#[cfg(test)]
#[test]
fn settings_read_only_at_startup_need_a_restart() {
    let config = |text: &str| Config::parse(text).unwrap();
    let base = config("access: {api-keys: [one]}\n");
    for changed in [
        "server: {commercial-mode: true}\naccess: {api-keys: [one]}\n",
        "realtime: {max-sockets-per-key: 2}\naccess: {api-keys: [one]}\n",
        "access: {api-keys: [one, your-api-key-1]}\n",
    ] {
        assert!(startup_changed(&base, &config(changed)), "{changed}");
    }
    // The same effective values, written out.
    let written = concat!(
        "server: {commercial-mode: false}\n",
        "realtime: {ping-interval-seconds: 30}\n",
        "access: {api-keys: [one]}\n",
    );
    assert!(!startup_changed(&base, &config(written)));
    // The installed guard reads the current keys, so dropping the example one works at once.
    let example = config("access: {api-keys: [one, your-api-key-1]}\n");
    assert!(!startup_changed(&example, &base));
}
