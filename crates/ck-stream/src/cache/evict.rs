use std::time::Duration;

use super::{Cache, Inner};

pub(super) enum Need {
    Slot,
    Frames(usize),
    ResidentFrames(usize),
    Metadata(usize),
}

impl Need {
    fn shortage(&self, inner: &Inner) -> usize {
        // Another eviction may have made room while we waited for the fence.
        match *self {
            Need::Slot => usize::from(!inner.pool.has_slot()),
            Need::Frames(count) => count.saturating_sub((inner.pool.capacity() - inner.pool.used()) as usize),
            // Free frames may still need pages that the backing filesystem cannot provide.
            Need::ResidentFrames(count) => count,
            Need::Metadata(bytes) => {
                let used = inner.retention.metadata.load(std::sync::atomic::Ordering::Acquire);
                bytes.saturating_sub(inner.limits.total_metadata_bytes.saturating_sub(used))
            }
        }
    }
}

impl Cache {
    pub(super) fn unqueue(&mut self, id: u64) {
        if let Some(read) = self.streams.get_mut(&id).unwrap().idle_key.take() {
            self.idle.remove(&(read, id));
        }
    }

    fn members(&self, id: u64) -> impl Iterator<Item = u64> {
        std::iter::once(id).chain(self.streams[&id].dependents.iter().copied())
    }

    /// Recheck under the cache lock: a reader may have attached again since the last
    /// reader released the stream lock. The newest read sets the age of the whole unit.
    pub(super) fn refresh(&mut self, id: u64) {
        if !self.streams.contains_key(&id) {
            return;
        }
        self.unqueue(id);
        let mut key = (Duration::ZERO, 0);
        for member in self.members(id) {
            let stream = &self.streams[&member].stream;
            if stream.is_kept() || !stream.is_idle() {
                return;
            }
            key = key.max((stream.last_read(), member));
        }
        self.streams.get_mut(&id).unwrap().idle_key = Some(key);
        self.idle.insert((key, id));
    }

    fn gain(&self, id: u64, key: (Duration, u64), exclude: Option<u64>, need: &Need) -> usize {
        let grouped = !self.streams[&id].dependents.is_empty();
        let mut total = 0;
        for member in self.members(id) {
            let stream = &self.streams[&member].stream;
            let state = stream.state.lock();
            // An attach can have taken the stream lock but not yet the cache lock. Once
            // we observe this state the retention fence prevents any further reads.
            if Some(member) == exclude || stream.is_kept() || !state.idle() || (stream.last_read(), member) > key {
                return 0;
            }
            let leased = stream.leased_frames(&state) > 0;
            if leased && grouped {
                return 0;
            }
            total += match need {
                Need::Slot => state.slot_count(),
                Need::Frames(_) | Need::ResidentFrames(_) => stream.reclaimable(&state),
                Need::Metadata(_) if leased => 0,
                Need::Metadata(_) => state.reclaimable_metadata(),
            };
        }
        total
    }
}

impl Inner {
    /// Evict nothing unless the least recently read idle units can cover the shortage.
    pub(super) fn evict(&self, exclude: Option<u64>, need: Need) -> bool {
        let _retention = self.retention.retain();
        let wanted = need.shortage(self);
        let mut cache = self.cache.lock();
        let mut victims = Vec::new();
        let mut found = 0;
        for &(key, id) in &cache.idle {
            if found >= wanted {
                break;
            }
            let returned = cache.gain(id, key, exclude, &need);
            if returned > 0 {
                found += returned;
                victims.extend(cache.members(id));
            }
        }
        if found < wanted {
            return false;
        }
        #[cfg(test)]
        if let Some(hook) = self.evict_hook.lock().take() {
            hook();
        }
        for id in victims {
            let stream = cache.take(id).unwrap().stream;
            stream.invalidate_locked(&mut stream.state.lock());
        }
        true
    }
}
