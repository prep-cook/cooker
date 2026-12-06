// Source: prep-cook/cooker 546ca49d crates/ck-server/src/scheduling/refresh.rs.
//! Background credential-refresh reservations and backoff.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use ck_provider::exec::ExecError;

use super::credential_store::QueuedRefresh;

struct Entry {
    identity: QueuedRefresh,
    next: Instant,
    invalid_grants: u32,
    running: bool,
}

#[derive(Default)]
pub(super) struct RefreshState {
    entries: HashMap<String, Entry>,
}

impl RefreshState {
    /// A running job keeps its reservation even past its worker bound or replacement of its ID.
    pub(super) fn reserve(&mut self, id: &str, identity: QueuedRefresh, now: Instant) -> bool {
        let fresh = || Entry {
            identity,
            next: now,
            invalid_grants: 0,
            running: false,
        };
        let entry = self.entries.entry(id.to_owned()).or_insert_with(fresh);
        if entry.running {
            return false;
        }
        if !entry.identity.same_credential(identity) {
            *entry = fresh();
        }
        if entry.next > now {
            return false;
        }
        entry.identity = identity;
        entry.running = true;
        true
    }

    pub(super) fn finish(
        &mut self,
        id: &str,
        identity: QueuedRefresh,
        next_identity: QueuedRefresh,
        error: Option<&ExecError>,
        ineffective: bool,
        now: Instant,
    ) {
        let Some(entry) = self
            .entries
            .get_mut(id)
            .filter(|entry| entry.running && entry.identity == identity)
        else {
            return;
        };
        entry.running = false;
        entry.identity = next_identity;
        let seconds = if let Some(error) = error {
            if ck_provider::classify::is_invalid_grant(error.status, &String::from_utf8_lossy(&error.body)) {
                let seconds = (60u64 << entry.invalid_grants.min(5)).min(1800);
                entry.invalid_grants += u32::from(seconds < 1800);
                seconds
            } else {
                entry.invalid_grants = 0;
                300
            }
        } else {
            entry.invalid_grants = 0;
            if ineffective { 30 } else { 0 }
        };
        entry.next = now + Duration::from_secs(seconds);
    }

    pub(super) fn release(&mut self, id: &str, identity: QueuedRefresh) {
        if self
            .entries
            .get(id)
            .is_some_and(|entry| entry.running && entry.identity == identity)
        {
            self.entries.remove(id);
        }
    }

    pub(super) fn retry_at(&self, id: &str, identity: QueuedRefresh) -> Option<Instant> {
        self.entries
            .get(id)
            .filter(|entry| !entry.running && entry.identity.same_credential(identity))
            .map(|entry| entry.next)
    }

    pub(super) fn reconcile(&mut self, revisions: &HashMap<&str, u64>) {
        self.entries
            .retain(|id, entry| entry.running || revisions.contains_key(id.as_str()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ck_provider::exec::FailureScope;

    use crate::runtime::credential_store::{RefreshTrigger, Registered};

    fn identity(revision: u64) -> QueuedRefresh {
        QueuedRefresh {
            revision,
            registered: Registered {
                registration: revision,
                credential_version: 1,
            },
            trigger: RefreshTrigger::Due,
        }
    }

    #[test]
    fn refresh_state_preserves_baseline_backoff_without_transferring_to_replacement() {
        let old = identity(1);
        let new = identity(2);
        let mut now = Instant::now();
        let mut state = RefreshState::default();
        let unavailable = ExecError::local(503, FailureScope::Transport, "synthetic failure");
        let invalid_grant = ExecError::local(400, FailureScope::Credential, r#"{"error":"invalid_grant"}"#);
        assert!(state.reserve("a", old, now));
        assert!(
            !state.reserve("a", new, now + Duration::from_secs(600)),
            "outstanding job owns its reservation"
        );
        for (error, ineffective, delay) in [
            (Some(&unavailable), false, 300),
            (None, true, 30),
            (Some(&invalid_grant), false, 60),
            (Some(&invalid_grant), false, 120),
            (Some(&invalid_grant), false, 240),
            (Some(&invalid_grant), false, 480),
            (Some(&invalid_grant), false, 960),
            (Some(&invalid_grant), false, 1800),
            (Some(&invalid_grant), false, 1800),
        ] {
            state.finish("a", old, old, error, ineffective, now);
            assert!(!state.reserve("a", old, now + Duration::from_secs(delay - 1)));
            now += Duration::from_secs(delay);
            assert!(state.reserve("a", old, now));
        }
        state.finish("a", old, old, Some(&invalid_grant), false, now);
        assert!(state.reserve("a", new, now), "replacement must not inherit old backoff");
        state.release("a", old);
        assert!(
            !state.reserve("a", new, now),
            "old release must not erase new reservation"
        );
    }
}
