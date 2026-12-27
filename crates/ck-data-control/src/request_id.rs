//! Request IDs: u64 values from an atomic counter that may
//! wrap. A value is only handed out after it claims occupancy in the live set; a value still
//! in use is skipped, never reused, and returns to the pool only when its last holder drops
//! it. A full set is refused at once, with a search bounded by the set's size.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::places::Place;

/// A local request number. Not a stream, session, record or provider ID, not a credential,
/// and not unique across restarts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RequestId(u64);

impl RequestId {
    pub fn get(self) -> u64 {
        self.0
    }
}

impl std::fmt::Display for RequestId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// Every live request ID is taken: the request is refused, nothing is reused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdsExhausted;

impl std::fmt::Display for IdsExhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("no request ID is free")
    }
}

impl std::error::Error for IdsExhausted {}

/// The allocator and live set. Cheap to clone; clones share the set.
#[derive(Clone)]
pub struct RequestIds {
    inner: Arc<Ids>,
}

struct Ids {
    next: AtomicU64,
    /// Values are taken modulo this; `None` is the whole u64 range. Only tests narrow it.
    domain: Option<u64>,
    capacity: usize,
    live: Mutex<HashSet<u64>>,
}

/// One holder of a claimed request ID. Clones are further holders of the same ID; the ID
/// is released when the last one drops. The request's place among those of its key is free once
/// every holder has left it or dropped.
#[derive(Clone)]
pub struct RequestHold {
    claim: Arc<Claim>,
    place: Option<Arc<Place>>,
}

struct Claim {
    id: RequestId,
    ids: Arc<Ids>,
}

impl RequestIds {
    /// At most this many requests hold an ID at once when the assembly layer gives no other
    /// bound.
    // ponytail: fixed at 65536 (owner decision 2026-11-19); make it a setting only when one
    // process must hold more requests in flight.
    pub const DEFAULT_CAPACITY: usize = 1 << 16;

    /// The u64 domain with at most `capacity` live IDs, starting at 0.
    pub fn new(capacity: usize) -> RequestIds {
        RequestIds::bounded(None, capacity, 0)
    }

    /// A narrowed domain of `domain` values (0 is the whole u64 range) whose counter starts
    /// at `start`; the capacity never exceeds the domain.
    fn bounded(domain: Option<u64>, capacity: usize, start: u64) -> RequestIds {
        let capacity = match domain {
            Some(domain) => capacity.min(usize::try_from(domain).unwrap_or(usize::MAX)),
            None => capacity,
        };
        RequestIds {
            inner: Arc::new(Ids {
                next: AtomicU64::new(domain.map_or(start, |domain| start % domain)),
                domain,
                capacity,
                live: Mutex::new(HashSet::new()),
            }),
        }
    }

    /// Claims the next free ID, skipping values still held.
    pub fn claim(&self) -> Result<RequestHold, IdsExhausted> {
        let ids = &self.inner;
        let mut live = ids.lock();
        if live.len() >= ids.capacity {
            return Err(IdsExhausted);
        }
        // The set cannot change while it is locked, and the counter yields distinct values
        // for a whole turn of the domain, so one of these `len + 1` candidates is free.
        for _ in 0..=live.len() {
            let candidate = ids.take();
            if live.insert(candidate) {
                return Ok(RequestHold {
                    claim: Arc::new(Claim {
                        id: RequestId(candidate),
                        ids: ids.clone(),
                    }),
                    place: None,
                });
            }
        }
        Err(IdsExhausted)
    }

    /// How many IDs are held now.
    pub fn live(&self) -> usize {
        self.inner.lock().len()
    }

    pub fn capacity(&self) -> usize {
        self.inner.capacity
    }
}

impl Ids {
    fn lock(&self) -> MutexGuard<'_, HashSet<u64>> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The next counter value; the counter wraps.
    fn take(&self) -> u64 {
        match self.domain {
            None => self.next.fetch_add(1, Ordering::Relaxed),
            Some(domain) => {
                let mut value = self.next.load(Ordering::Relaxed);
                loop {
                    let next = (value + 1) % domain;
                    match self
                        .next
                        .compare_exchange_weak(value, next, Ordering::Relaxed, Ordering::Relaxed)
                    {
                        Ok(taken) => return taken,
                        Err(current) => value = current,
                    }
                }
            }
        }
    }
}

impl RequestHold {
    pub fn id(&self) -> RequestId {
        self.claim.id
    }

    pub(crate) fn with_place(self, place: Option<Place>) -> Self {
        Self {
            place: place.map(Arc::new),
            ..self
        }
    }

    /// Gives up this holder's share of the request's place, and keeps its share of the ID.
    pub fn leave(&mut self) {
        self.place = None;
    }

    pub(crate) fn withdraw(&self) {
        if let Some(place) = &self.place {
            place.withdraw();
        }
    }
}

impl std::fmt::Debug for RequestHold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RequestHold").field(&self.claim.id.0).finish()
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.ids.lock().remove(&self.id.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(holds: &[RequestHold]) -> Vec<u64> {
        holds.iter().map(|hold| hold.id().get()).collect()
    }

    #[test]
    fn ids_count_up_and_return_on_release() {
        let pool = RequestIds::new(8);
        let holds: Vec<_> = (0..3).map(|_| pool.claim().unwrap()).collect();
        assert_eq!(ids(&holds), [0, 1, 2]);
        assert_eq!(pool.live(), 3);
        drop(holds);
        assert_eq!(pool.live(), 0);
    }

    /// In a four-value domain the counter wraps past values still held.
    #[test]
    fn wraparound_skips_values_still_held() {
        let pool = RequestIds::bounded(Some(4), 4, 0);
        let a = pool.claim().unwrap();
        let b = pool.claim().unwrap();
        let c = pool.claim().unwrap();
        assert_eq!(ids(&[a.clone(), b.clone(), c.clone()]), [0, 1, 2]);
        drop(b);
        let d = pool.claim().unwrap();
        assert_eq!(d.id().get(), 3);
        // The counter wrapped to 0, which `a` holds, then 1, which `b` released; 2 is `c`'s.
        let e = pool.claim().unwrap();
        assert_eq!(e.id().get(), 1);
        drop((a, c, d, e));
        assert_eq!(pool.live(), 0);
    }

    /// All values held is an explicit refusal; a release makes room again.
    #[test]
    fn a_full_set_is_refused_until_a_release() {
        let pool = RequestIds::bounded(Some(4), 4, 0);
        let mut holds: Vec<_> = (0..4).map(|_| pool.claim().unwrap()).collect();
        assert_eq!(pool.claim().unwrap_err(), IdsExhausted);
        assert_eq!(pool.claim().unwrap_err(), IdsExhausted);
        drop(holds.remove(2));
        // The counter is back at 0 and 1, both held; 2 is the free one.
        let again = pool.claim().unwrap();
        assert_eq!(again.id().get(), 2);
        assert_eq!(pool.claim().unwrap_err(), IdsExhausted);
    }

    #[test]
    fn a_capacity_below_the_domain_is_refused_early() {
        let pool = RequestIds::bounded(Some(4), 2, 0);
        let _a = pool.claim().unwrap();
        let _b = pool.claim().unwrap();
        assert_eq!(pool.claim().unwrap_err(), IdsExhausted);
        // The capacity never exceeds the domain.
        assert_eq!(RequestIds::bounded(Some(4), 9, 0).capacity(), 4);
    }

    /// The last of several holders returns the ID.
    #[test]
    fn the_last_holder_releases() {
        let pool = RequestIds::bounded(Some(4), 4, 0);
        let first = pool.claim().unwrap();
        let second_holder = first.clone();
        drop(first);
        assert_eq!(pool.live(), 1);
        // Wrapping all the way around does not reuse the held value.
        let others: Vec<_> = (0..3).map(|_| pool.claim().unwrap()).collect();
        assert_eq!(ids(&others), [1, 2, 3]);
        assert_eq!(pool.claim().unwrap_err(), IdsExhausted);
        drop(second_holder);
        assert_eq!(pool.claim().unwrap().id().get(), 0);
    }

    /// The whole u64 range wraps from `u64::MAX` to 0.
    #[test]
    fn the_u64_counter_wraps() {
        let pool = RequestIds::bounded(None, 4, u64::MAX);
        let holds: Vec<_> = (0..3).map(|_| pool.claim().unwrap()).collect();
        assert_eq!(ids(&holds), [u64::MAX, 0, 1]);
    }

    #[test]
    fn concurrent_claims_are_distinct() {
        let pool = RequestIds::new(RequestIds::DEFAULT_CAPACITY);
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let pool = pool.clone();
                std::thread::spawn(move || (0..500).map(|_| pool.claim().unwrap()).collect::<Vec<_>>())
            })
            .collect();
        let holds: Vec<RequestHold> = threads.into_iter().flat_map(|t| t.join().unwrap()).collect();
        let distinct: HashSet<u64> = holds.iter().map(|hold| hold.id().get()).collect();
        assert_eq!(distinct.len(), 4000);
        assert_eq!(pool.live(), 4000);
        drop(holds);
        assert_eq!(pool.live(), 0);
    }
}
