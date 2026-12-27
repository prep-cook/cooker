//! Bounded retention of thinking signatures across all model groups.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

const TTL: Duration = Duration::from_secs(3 * 3600);
pub(super) const MAX_ENTRIES: usize = 10_240;
pub(super) const MAX_BYTES: usize = 32 << 20;

type Key = Arc<(String, String)>;

#[derive(Default)]
pub(super) struct Signatures {
    entries: HashMap<Key, (Vec<u8>, Instant)>,
    // Keep age ordered so inserting at capacity does not scan every model group.
    ages: BTreeSet<(Instant, Key)>,
    bytes: usize,
}

impl Signatures {
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(super) fn put(&mut self, key: (String, String), signature: &[u8], now: Instant) -> bool {
        let bytes = size(&key, signature);
        if bytes > MAX_BYTES {
            return false;
        }
        self.remove(&key);
        while self.entries.len() >= MAX_ENTRIES || self.bytes + bytes > MAX_BYTES {
            self.evict_oldest();
        }
        let key = Arc::new(key);
        self.bytes += bytes;
        self.ages.insert((now, key.clone()));
        self.entries.insert(key, (signature.to_vec(), now));
        true
    }

    pub(super) fn get(&mut self, key: &(String, String), now: Instant) -> Option<Vec<u8>> {
        let (key, (signature, last)) = self.entries.get_key_value(key)?;
        if now.duration_since(*last) > TTL {
            let key = key.clone();
            self.remove(&key);
            return None;
        }
        let key = key.clone();
        let signature = signature.clone();
        self.ages.remove(&(*last, key.clone()));
        self.ages.insert((now, key.clone()));
        self.entries.get_mut(&key).unwrap().1 = now;
        Some(signature)
    }

    pub(super) fn sweep(&mut self, now: Instant) {
        while self
            .ages
            .first()
            .is_some_and(|(last, _)| now.duration_since(*last) > TTL)
        {
            self.evict_oldest();
        }
    }

    fn evict_oldest(&mut self) {
        let (_, key) = self.ages.pop_first().unwrap();
        let (signature, _) = self.entries.remove(&key).unwrap();
        self.bytes -= size(&key, &signature);
    }

    fn remove(&mut self, key: &(String, String)) {
        if let Some((key, (signature, last))) = self.entries.remove_entry(key) {
            self.bytes -= size(&key, &signature);
            self.ages.remove(&(last, key));
        }
    }
}

fn size(key: &(String, String), signature: &[u8]) -> usize {
    key.0.len() + key.1.len() + signature.len()
}
