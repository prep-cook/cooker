//! Connections that sign in once and stay, such as a RESP subscriber: they end when the
//! published management key or remote policy changes.
use std::sync::{Mutex, MutexGuard, PoisonError};

use ck_config::Config;
use tokio_util::sync::CancellationToken;

/// What the connections now open were admitted under, and the token that ends them all.
struct Admitted {
    secret: String,
    allow_remote: bool,
    end: CancellationToken,
}

impl Admitted {
    fn new(cfg: &Config) -> Self {
        Self {
            secret: cfg.management.secret_key.clone(),
            allow_remote: cfg.management.allow_remote,
            end: CancellationToken::new(),
        }
    }

    fn matches(&self, cfg: &Config) -> bool {
        self.secret == cfg.management.secret_key && self.allow_remote == cfg.management.allow_remote
    }
}

pub(super) struct Connections(Mutex<Admitted>);

impl Connections {
    pub(super) fn new(cfg: &Config) -> Self {
        Self(Mutex::new(Admitted::new(cfg)))
    }

    fn admitted(&self) -> MutexGuard<'_, Admitted> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn config_published(&self, cfg: &Config) {
        let mut admitted = self.admitted();
        if !admitted.matches(cfg) {
            admitted.end.cancel();
            *admitted = Admitted::new(cfg);
        }
    }

    /// The token of a connection whose key was checked against `cfg`. It is cancelled when the
    /// published key or remote policy changes, and already is when `cfg` no longer holds them.
    pub(super) fn token(&self, cfg: &Config) -> CancellationToken {
        let admitted = self.admitted();
        if admitted.matches(cfg) {
            return admitted.end.clone();
        }
        let ended = CancellationToken::new();
        ended.cancel();
        ended
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(secret: &str, allow_remote: bool) -> Config {
        let mut cfg = Config::default();
        cfg.management.secret_key = secret.into();
        cfg.management.allow_remote = allow_remote;
        cfg
    }

    #[test]
    fn a_key_checked_against_replaced_rules_gets_an_ended_token() {
        let connections = Connections::new(&cfg("a", false));
        let held = connections.token(&cfg("a", false));
        connections.config_published(&cfg("a", false));
        assert!(!held.is_cancelled());
        connections.config_published(&cfg("b", false));
        assert!(held.is_cancelled());
        // The key was checked against rules read before these were published.
        assert!(connections.token(&cfg("a", false)).is_cancelled());
        assert!(connections.token(&cfg("b", true)).is_cancelled());
        assert!(!connections.token(&cfg("b", false)).is_cancelled());
    }
}
