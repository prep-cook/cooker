//! Generation-checked replay storage. A miss reserves a tombstone so even two
//! requests that both missed cannot overwrite one another's results.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub(crate) const TTL: Duration = Duration::from_secs(3600);
pub(crate) const SWEEP_INTERVAL: Duration = Duration::from_secs(600);
const MAX_ENTRIES: usize = 10240;
const EVICT_BATCH: usize = 128;
const MAX_TOTAL_BYTES: usize = 256 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Snapshot(u64);

struct Entry<T> {
    value: T,
    bytes: usize,
    at: Instant,
    generation: Snapshot,
}

#[derive(Default)]
struct Inner<T> {
    entries: HashMap<String, Entry<T>>,
    total: usize,
    generation: u64,
    swept: Option<Instant>,
}

impl<T> Inner<T> {
    fn sweep(&mut self, now: Instant) {
        if self.swept.is_some_and(|at| now.duration_since(at) < SWEEP_INTERVAL) {
            return;
        }
        self.swept = Some(now);
        self.entries.retain(|_, entry| {
            let keep = now.duration_since(entry.at) <= TTL;
            if !keep {
                self.total -= entry.bytes;
            }
            keep
        });
    }

    fn enforce(&mut self) {
        while self.entries.len() > MAX_ENTRIES || self.total > MAX_TOTAL_BYTES {
            let mut oldest: Vec<_> = self.entries.iter().map(|(k, e)| (e.at, k.clone())).collect();
            oldest.sort();
            for (_, key) in oldest.into_iter().take(EVICT_BATCH) {
                if let Some(entry) = self.entries.remove(&key) {
                    self.total -= entry.bytes;
                }
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct Store<T>(Mutex<Inner<T>>);

impl<T: Default + Clone> Store<T> {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner<T>> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn get(&self, key: &str, now: Instant) -> (T, Snapshot) {
        let mut inner = self.lock();
        inner.sweep(now);
        if let Some(entry) = inner.entries.get_mut(key).filter(|e| now.duration_since(e.at) <= TTL) {
            entry.at = now;
            return (entry.value.clone(), entry.generation);
        }
        inner.generation += 1;
        let generation = Snapshot(inner.generation);
        let entry = Entry {
            value: T::default(),
            bytes: key.len(),
            at: now,
            generation,
        };
        if let Some(old) = inner.entries.insert(key.to_owned(), entry) {
            inner.total -= old.bytes;
        }
        inner.total += key.len();
        inner.enforce();
        (T::default(), generation)
    }

    /// The provider returns the number of content bytes left after the write.
    pub(crate) fn update(
        &self,
        key: &str,
        snapshot: Snapshot,
        now: Instant,
        change: impl FnOnce(&mut T) -> usize,
    ) -> bool {
        let mut inner = self.lock();
        inner.sweep(now);
        let Some(entry) = inner.entries.get(key).filter(|e| e.generation == snapshot) else {
            return false;
        };
        let mut value = entry.value.clone();
        drop(inner);
        // Comparing large turns must not block other sessions. Recheck the generation on return.
        let bytes = change(&mut value);
        self.lock().replace(key, snapshot, now, value, bytes)
    }

    pub(crate) fn delete_without_sweep(&self, key: &str, snapshot: Snapshot) -> bool {
        self.lock().replace(key, snapshot, Instant::now(), T::default(), 0)
    }

    #[cfg(test)]
    pub(crate) fn stats(&self) -> (usize, usize) {
        let inner = self.lock();
        (inner.entries.len(), inner.total)
    }
}

impl<T> Inner<T> {
    fn replace(&mut self, key: &str, snapshot: Snapshot, now: Instant, value: T, bytes: usize) -> bool {
        let Some(entry) = self.entries.get_mut(key).filter(|e| e.generation == snapshot) else {
            return false;
        };
        self.total -= entry.bytes;
        entry.value = value;
        entry.bytes = key.len() + bytes;
        self.total += entry.bytes;
        self.generation += 1;
        entry.generation = Snapshot(self.generation);
        entry.at = entry.at.max(now);
        self.enforce();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_newer_write_wins_while_turns_are_compared() {
        let cache = Store::<usize>::default();
        let now = Instant::now();
        let (_, snapshot) = cache.get("k", now);
        assert!(!cache.update("k", snapshot, now, |value| {
            assert!(cache.0.try_lock().is_ok());
            assert!(cache.delete_without_sweep("k", snapshot));
            *value = 1;
            1
        }));
        assert_eq!(cache.get("k", now).0, 0);
        assert_eq!(cache.stats(), (1, 1));
    }

    #[test]
    fn eviction_counts_keys_and_invalidates_outstanding_snapshots() {
        let cache = Store::<usize>::default();
        let now = Instant::now();
        let (_, stale) = cache.get("first", now);
        assert!(cache.update("first", stale, now, |_| MAX_TOTAL_BYTES - 5));
        let (_, stale) = cache.get("first", now);
        cache.get("next", now + Duration::from_secs(1));
        assert_eq!(cache.stats(), (0, 0));
        cache.get("first", now);
        assert!(!cache.delete_without_sweep("first", stale));
    }
}
