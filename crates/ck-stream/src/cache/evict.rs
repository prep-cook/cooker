use std::{
    collections::{HashMap, HashSet},
    ops::Bound::{Excluded, Unbounded},
    sync::Arc,
};

use super::Inner;
use crate::publication::Stream;

pub(super) enum Need {
    Slot,
    Frames(usize),
    Metadata(usize),
}

impl Need {
    // Rebuilding a request can charge metadata before the response reader opens.
    fn protects_dependent(&self, stream: &Stream, exclude: Option<u64>) -> bool {
        matches!(self, Need::Metadata(_)) && stream.request().is_some_and(|request| Some(request.id) == exclude)
    }

    fn shortage(&self, inner: &Inner) -> usize {
        // Another eviction may have freed bytes while we waited for the fence.
        match *self {
            Need::Slot => 1,
            Need::Frames(count) => count,
            Need::Metadata(bytes) => {
                let used = inner.retention.metadata.load(std::sync::atomic::Ordering::Acquire);
                bytes.saturating_sub(inner.limits.total_metadata_bytes.saturating_sub(used))
            }
        }
    }
}

/// A request stream and the dependents holding it, as far as an eviction walk has reached them.
#[derive(Default)]
struct Unit {
    members: Vec<u64>,
    returned: usize,
    leased: bool,
}

/// The request stream whose unit `stream` belongs to: its request, or itself while dependents
/// hold it. A dependent that is invalidated, or whose request is excluded or uncached, stands
/// alone.
fn root(stream: &Arc<Stream>, exclude: Option<u64>, cached: impl Fn(u64) -> bool) -> Option<Arc<Stream>> {
    match stream.request() {
        Some(request) if !stream.is_invalidated() && Some(request.id) != exclude && cached(request.id) => {
            Some(request.clone())
        }
        Some(_) => None,
        None => stream.is_held().then(|| Arc::clone(stream)),
    }
}

impl Inner {
    /// Invalidate the least recently read streams that together cover the shortage.
    /// Skip units that return nothing. If the rest cannot cover the request, evict none.
    /// A request stream and its dependents are one unit, chosen for what invalidating all of
    /// them returns once the walk has reached every member, the request included, so its
    /// position is that of its most recently read member. A unit with an outstanding reader
    /// lease on any member stays whole.
    pub(super) fn evict(&self, exclude: Option<u64>, need: Need) -> bool {
        let _retention = self.retention.retain();
        let wanted = need.shortage(self);
        let mut cache = self.cache.lock();
        let mut victims = Vec::new();
        let mut chosen = HashSet::new();
        let mut units = HashMap::<u64, Unit>::new();
        let mut found = 0;
        let mut cursor = None;
        while found < wanted {
            let next = match cursor {
                None => cache.order.first(),
                Some(key) => cache.order.range((Excluded(key), Unbounded)).next(),
            };
            let Some(&key) = next else {
                break;
            };
            cursor = Some(key);
            if Some(key.1) == exclude || chosen.contains(&key.1) {
                continue;
            }
            let stream = cache.streams[&key.1].stream.clone();
            if stream.is_kept() || need.protects_dependent(&stream, exclude) {
                continue;
            }
            let state = stream.state.lock();
            // Queue timestamps are lower bounds. Once maintenance has observed a stream, the
            // fence holds off new reads, so one requeue at the real value is exact.
            let last_read = stream.last_read();
            if last_read != key.0 {
                drop(state);
                cache.requeue(key, last_read);
                continue;
            }
            let leased = stream.leased_frames(&state) > 0;
            let own = match need {
                Need::Slot => state.slot_count(),
                Need::Frames(_) => stream.reclaimable(&state),
                Need::Metadata(_) if leased => 0,
                Need::Metadata(_) => state.reclaimable_metadata(),
            };
            drop(state);
            let root = root(&stream, exclude, |id| cache.streams.contains_key(&id));
            let (returned, members) = match root {
                Some(root) => {
                    let unit = units.entry(root.id).or_default();
                    unit.members.push(key.1);
                    unit.returned += own;
                    unit.leased |= leased;
                    if unit.members.len() <= root.holders() {
                        continue;
                    }
                    let unit = units.remove(&root.id).unwrap();
                    if unit.leased {
                        continue;
                    }
                    (unit.returned, unit.members)
                }
                None => (own, vec![key.1]),
            };
            if returned > 0 {
                found += returned;
                chosen.extend(members.iter().copied());
                victims.extend(members);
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
            let stream = cache.remove(id).unwrap();
            stream.invalidate_locked(&mut stream.state.lock());
        }
        true
    }
}
