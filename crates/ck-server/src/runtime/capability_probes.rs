//! Tells the executors about every change to the credential set or configuration, so those
//! that probe their logins' capabilities do so.

use std::sync::Arc;

use super::state::Runtime;

impl Runtime {
    /// Starts the probes of the current logins, then follows each later change until the
    /// credential shutdown. The probes run in the background.
    pub fn start_capability_probes(self: &Arc<Self>) {
        let mut store = self.store.subscribe();
        let mut config = self.subscribe_config();
        let shutdown = self.codex_refreshes.shutdown.clone();
        let weak = Arc::downgrade(self);
        self.tasks.spawn(shutdown.run_until_cancelled_owned(async move {
            loop {
                store.borrow_and_update();
                let Some(rt) = weak.upgrade() else { return };
                // The logins first: a login is never probed with settings older than it is.
                let logins = rt.store.snapshot();
                while config.try_next().is_some() {}
                let cfg = &config.current().config;
                rt.executors.models_registered(&logins, cfg);
                let probes =
                    rt.executors
                        .devices
                        .copilot
                        .probe_models(&logins, cfg, super::model_updater::REFRESH_INTERVAL);
                drop(rt);
                let open = tokio::select! {
                    () = probes => true,
                    changed = store.changed() => changed.is_ok(),
                    changed = config.next() => changed.is_some(),
                };
                if !open {
                    return;
                }
            }
        }));
    }
}

#[cfg(test)]
#[path = "capability_probes_tests.rs"]
mod tests;
