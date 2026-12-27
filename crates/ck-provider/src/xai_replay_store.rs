//! The in-process Grok reasoning replay cache (internal/cache/xai_reasoning_replay_cache.go),
//! bounded by entry count, entry size and total size of keys and items.
//!
//! An entry outlives the response stream it came from, so it lives on the heap; the byte
//! bounds keep that heap bounded. Go bounds only the entry count. A turn's items are charged
//! to a [`Reservation`] before they are allocated, so the bounds hold while they are built.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::xai_replay::ReplayScope;

/// `XAIReasoningReplayCacheTTL`.
const TTL: Duration = Duration::from_secs(3600);
/// `XAIReasoningReplayCacheMaxEntries`.
const MAX_ENTRIES: usize = 10240;
/// `XAIReasoningReplayCacheEvictBatchSize`.
const EVICT_BATCH: usize = 128;
/// The largest turn one entry keeps, as the shared signed-thinking replay bounds it.
const MAX_ENTRY_BYTES: usize = crate::replay::MAX_BYTES_PER_ENTRY;
/// The most bytes all keys and items keep together; the oldest entries go first beyond it.
const MAX_BYTES: usize = 256 << 20;

struct Entry {
    items: Vec<Vec<u8>>,
    bytes: usize,
    timestamp: Instant,
}

#[derive(Default)]
struct Entries {
    map: HashMap<String, Entry>,
    bytes: usize,
    /// Bytes reservations hold for turns still being built.
    reserved: usize,
}

impl Entries {
    fn remove(&mut self, key: &str) {
        if let Some(entry) = self.map.remove(key) {
            self.bytes -= entry.bytes;
        }
    }

    /// Drops the oldest entries: a batch past the count bound, or down to a byte low-water mark.
    fn evict(&mut self, max_bytes: usize) {
        if self.map.len() <= MAX_ENTRIES && self.bytes <= max_bytes {
            return;
        }
        // Leave room for subsequent charges without sorting again at the next overflow.
        let max_bytes = if self.bytes > max_bytes {
            max_bytes - max_bytes / 16
        } else {
            max_bytes
        };
        let mut oldest: Vec<(Instant, String)> = self.map.iter().map(|(k, e)| (e.timestamp, k.clone())).collect();
        oldest.sort();
        let batch = if self.map.len() > MAX_ENTRIES { EVICT_BATCH } else { 0 };
        for (i, (_, key)) in oldest.into_iter().enumerate() {
            if i >= batch && self.bytes <= max_bytes {
                break;
            }
            self.remove(&key);
        }
    }
}

/// The in-process replay cache (Go's package-level map).
// ponytail: Go also purges expired entries from a background ticker; here an expired
// entry is dropped when read and the count and byte bounds limit memory.
pub(crate) struct Store {
    entries: Mutex<Entries>,
    /// [`MAX_ENTRY_BYTES`] and [`MAX_BYTES`].
    limits: (usize, usize),
}

impl Default for Store {
    fn default() -> Self {
        Self::with_limits(MAX_ENTRY_BYTES, MAX_BYTES)
    }
}

/// `xaiReasoningReplayCacheKey`.
fn cache_key(scope: &ReplayScope) -> Option<String> {
    let (model, session) = (scope.model_name.trim(), scope.session_key.trim());
    (!model.is_empty() && !session.is_empty())
        .then(|| crate::replay::key_digest(&format!("xai-reasoning-replay\0{model}\0{session}")))
}

impl Store {
    pub(crate) fn with_limits(entry: usize, total: usize) -> Self {
        Self {
            entries: Mutex::default(),
            limits: (entry, total),
        }
    }

    /// `GetXAIReasoningReplayItemsRequired`: a hit refreshes the entry's TTL.
    pub(crate) fn get(&self, scope: &ReplayScope) -> Option<Vec<Vec<u8>>> {
        let key = cache_key(scope)?;
        let mut entries = self.lock();
        let now = Instant::now();
        let entry = entries.map.get_mut(&key)?;
        if now.duration_since(entry.timestamp) > TTL {
            entries.remove(&key);
            return None;
        }
        entry.timestamp = now;
        Some(entry.items.clone())
    }

    /// Keeps the normalized `items` of a turn; false when the turn is larger than one entry
    /// may be. The reservation the items were built under ends here.
    pub(crate) fn put(&self, scope: &ReplayScope, items: Vec<Vec<u8>>, mut held: Reservation<'_>) -> bool {
        let Some(key) = cache_key(scope) else {
            return false;
        };
        let bytes: usize = items.iter().map(Vec::len).sum();
        if bytes > self.limits.0 {
            return false;
        }
        let bytes = key.len() + bytes;
        let mut entries = self.lock();
        entries.reserved -= std::mem::take(&mut held.bytes);
        entries.remove(&key);
        entries.bytes += bytes;
        let timestamp = Instant::now();
        entries.map.insert(
            key,
            Entry {
                items,
                bytes,
                timestamp,
            },
        );
        let room = self.limits.1 - entries.reserved;
        entries.evict(room);
        true
    }

    /// An empty reservation for a turn about to be built.
    pub(crate) fn reserve(&self) -> Reservation<'_> {
        Reservation { store: self, bytes: 0 }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Entries> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `DeleteXAIReasoningReplayItemRequired`.
    pub(crate) fn delete(&self, scope: &ReplayScope) {
        if let Some(key) = cache_key(scope) {
            self.lock().remove(&key);
        }
    }
}

/// Heap a turn's items take while they are built: charged against the entry bound and,
/// together with the entries, the total bound. Dropping it returns the bytes.
pub(crate) struct Reservation<'a> {
    store: &'a Store,
    bytes: usize,
}

impl Reservation<'_> {
    /// Runs `check` with `bytes` charged; `None`, without running it, when the charge is
    /// refused. What `check` allocates is freed when it returns, so the charge ends then.
    pub(crate) fn scratch<T>(&mut self, bytes: usize, check: impl FnOnce() -> T) -> Option<T> {
        if !self.charge(bytes) {
            return None;
        }
        let result = check();
        self.release(bytes);
        Some(result)
    }

    /// Returns `bytes` of the charge once what they paid for is freed.
    pub(crate) fn release(&mut self, bytes: usize) {
        self.bytes -= bytes;
        self.store.lock().reserved -= bytes;
    }

    /// Charges `bytes` more before they are allocated, evicting the oldest entries to make
    /// room; false, charging nothing, when the turn would outgrow an entry or reservations
    /// would outgrow the cache.
    pub(crate) fn charge(&mut self, bytes: usize) -> bool {
        let (entry, total) = self.store.limits;
        let Some(next) = self.bytes.checked_add(bytes).filter(|n| *n <= entry) else {
            return false;
        };
        let mut entries = self.store.lock();
        let Some(reserved) = entries.reserved.checked_add(bytes).filter(|r| *r <= total) else {
            return false;
        };
        entries.reserved = reserved;
        entries.evict(total - reserved);
        self.bytes = next;
        true
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if self.bytes > 0 {
            self.store.lock().reserved -= self.bytes;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What each entry's key takes of the total.
    const KEY: usize = 64;

    fn scope(session: &str) -> ReplayScope {
        ReplayScope {
            model_name: "grok-4.3".into(),
            session_key: session.into(),
        }
    }

    /// A turn larger than an entry is refused, and the oldest entries leave once the total
    /// passes its bound; the byte count follows every insert, replacement and removal.
    #[test]
    fn entries_are_bounded_in_bytes() {
        // One byte short of three entries.
        let store = Store::with_limits(10_000, 3 * (10_000 + KEY) - 1);
        assert!(!store.put(&scope("big"), vec![vec![b'x'; 10_001]], store.reserve()));
        for session in ["a", "b", "c"] {
            assert!(store.put(&scope(session), vec![vec![b'x'; 10_000]], store.reserve()));
        }
        let bytes = || store.entries.lock().unwrap().bytes;
        assert_eq!(bytes(), 20_000 + 2 * KEY);
        assert!(store.get(&scope("a")).is_none(), "the oldest entry stays");
        assert!(store.get(&scope("c")).is_some());
        assert!(store.put(&scope("c"), vec![vec![b'x'; 4_000]], store.reserve()));
        assert_eq!(bytes(), 14_000 + 2 * KEY);
        store.delete(&scope("b"));
        assert_eq!(bytes(), 4_000 + KEY);
    }

    /// A multi-megabyte session id is kept as a digest, which counts toward the total.
    #[test]
    fn a_session_of_any_length_costs_a_fixed_key() {
        let store = Store::with_limits(10, 100);
        let session = "s".repeat(8 << 20);
        assert!(store.put(&scope(&session), vec![vec![b'x'; 10]], store.reserve()));
        assert_eq!(store.entries.lock().unwrap().bytes, 10 + KEY);
        assert!(store.get(&scope(&session)).is_some());
        assert!(store.get(&scope(&format!("{session}t"))).is_none());
    }

    /// A reservation is refused past the entry bound or the cache's room, evicts the oldest
    /// entries to fit, and returns its bytes when dropped or when its turn is kept; a kept
    /// turn evicts entries to leave room for other reservations.
    #[test]
    fn reservations_bound_turns_before_they_are_built() {
        let store = Store::with_limits(10_000, 25_000);
        assert!(store.put(&scope("a"), vec![vec![b'x'; 10_000]], store.reserve()));
        assert!(store.put(&scope("b"), vec![vec![b'x'; 10_000]], store.reserve()));
        let state = || {
            let entries = store.entries.lock().unwrap();
            (entries.bytes, entries.reserved)
        };
        let mut first = store.reserve();
        assert!(
            first.charge(6_000) && !first.charge(4_001),
            "an entry holds 10,000 bytes"
        );
        assert_eq!(state(), (10_000 + KEY, 6_000), "the oldest entry made room");
        assert!(store.get(&scope("a")).is_none());
        let mut second = store.reserve();
        assert!(second.charge(10_000));
        assert!(!store.reserve().charge(9_001), "reservations fill the cache");
        assert_eq!(state(), (0, 16_000));
        drop(second);
        assert_eq!(state(), (0, 6_000));
        assert!(store.put(&scope("c"), vec![vec![b'x'; 4_000]], first));
        assert_eq!(state(), (4_000 + KEY, 0));
        let mut other = store.reserve();
        assert!(other.charge(10_000));
        assert!(store.put(&scope("d"), vec![vec![b'x'; 10_000]], store.reserve()));
        assert!(store.put(&scope("e"), vec![vec![b'x'; 10_000]], store.reserve()));
        assert_eq!(
            state(),
            (10_000 + KEY, 10_000),
            "entries leave room for what is reserved"
        );
    }

    #[test]
    fn byte_overflow_leaves_room_for_more_charges() {
        let bytes = 64 + KEY;
        let store = Store::with_limits(64, 64 * bytes);
        for i in 0..64 {
            assert!(store.put(&scope(&i.to_string()), vec![vec![b'x'; 64]], store.reserve()));
        }
        let mut held = store.reserve();
        assert!(held.charge(1));
        let after_overflow = store.lock().bytes;
        assert_eq!(after_overflow, 60 * bytes);
        assert!(held.charge(63));
        assert_eq!(store.lock().bytes, after_overflow);
        assert!(store.get(&scope("0")).is_none());
        assert!(store.get(&scope("63")).is_some());
    }

    /// A kept turn's reservation becomes its entry in one step, so it does not count twice
    /// and evict an entry the cache has room for.
    #[test]
    fn a_kept_turn_hands_over_its_reservation() {
        let store = Store::with_limits(10_000, 25_000 + 3 * KEY);
        assert!(store.put(&scope("a"), vec![vec![b'x'; 10_000]], store.reserve()));
        assert!(store.put(&scope("b"), vec![vec![b'x'; 10_000]], store.reserve()));
        let mut held = store.reserve();
        assert!(held.charge(5_000));
        assert!(store.put(&scope("c"), vec![vec![b'x'; 5_000]], held));
        assert_eq!(store.entries.lock().unwrap().bytes, 25_000 + 3 * KEY);
        assert!(store.get(&scope("a")).is_some());
    }
}
