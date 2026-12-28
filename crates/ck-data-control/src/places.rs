//! What a client key may ask for and how much at once: its models, and the places of its
//! requests, held in memory under the id of the key.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use ck_config::gostr::GoStr;
use ck_config::{Config, wildcard};
use ck_quota::upstream::canonical_model;

/// The span `requests-per-minute` counts over.
const MINUTE: Duration = Duration::from_secs(60);

/// Whether a key held to the patterns `models` may ask for `model`, whose thinking suffix does
/// not count. `None` is a key without that setting.
pub fn allowed(models: Option<&[String]>, model: &str) -> bool {
    models.is_none_or(|patterns| {
        let model = canonical_model(model).go_lower();
        patterns
            .iter()
            .any(|pattern| wildcard::wildcard(pattern, model.as_str()))
    })
}

/// Why a client key may not begin another request now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Full {
    /// As many of its requests as allowed are under way.
    AtOnce,
    /// As many of its requests as allowed were admitted within a minute; the next place is free
    /// after `wait`.
    Minute { wait: Duration },
}

/// The keys that have a limit, by id.
#[derive(Default)]
pub(crate) struct Places(Mutex<HashMap<String, Arc<KeyPlaces>>>);

#[derive(Default)]
struct KeyPlaces(Mutex<Taken>);

#[derive(Default)]
struct Taken {
    at_once: Option<u64>,
    per_minute: Option<u64>,
    running: u64,
    /// When the requests of the last minute were admitted, oldest first. Empty without
    /// `per_minute`.
    admitted: VecDeque<Instant>,
}

/// The place of one request; dropping it ends the request for its key.
pub(crate) struct Place {
    /// Not the key's id: a request that outlives its key must not free a place of a new key
    /// with the same id.
    key: Arc<KeyPlaces>,
    admitted: Instant,
    running: bool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Places {
    /// Takes the limits of `config`. A key that keeps one keeps its places; every other key is
    /// forgotten.
    pub(crate) fn configure(&self, config: &Config) {
        let mut keys = lock(&self.0);
        let mut before = std::mem::take(&mut *keys);
        for key in &config.client_keys {
            if key.max_concurrent_requests.is_none() && key.requests_per_minute.is_none() {
                continue;
            }
            let places = before.remove(&key.id).unwrap_or_default();
            {
                let mut taken = lock(&places.0);
                taken.at_once = key.max_concurrent_requests;
                taken.per_minute = key.requests_per_minute;
            }
            keys.insert(key.id.clone(), places);
        }
    }

    /// A place for a request of the key `id` that arrives at `now`; `None` for a key without a
    /// limit. Both limits are checked and the place is taken under one lock.
    pub(crate) fn take(&self, id: &str, now: Instant) -> Result<Option<Place>, Full> {
        self.reserve(id, now, true)
    }

    /// A session holds the concurrent place. Its turn only needs a reversible minute entry.
    pub(crate) fn count(&self, id: &str, now: Instant) -> Result<Option<Place>, Full> {
        self.reserve(id, now, false)
    }

    fn reserve(&self, id: &str, now: Instant, running: bool) -> Result<Option<Place>, Full> {
        let Some(key) = lock(&self.0).get(id).cloned() else {
            return Ok(None);
        };
        let mut taken = lock(&key.0);
        if running && taken.at_once.is_some_and(|most| taken.running >= most) {
            return Err(Full::AtOnce);
        }
        taken.count(now)?;
        taken.running += u64::from(running);
        drop(taken);
        Ok(Some(Place {
            key,
            admitted: now,
            running,
        }))
    }
}

impl Taken {
    /// Counts a request admitted at `now` towards the minute, unless that is full.
    fn count(&mut self, now: Instant) -> Result<(), Full> {
        let Some(most) = self.per_minute else {
            self.admitted.clear();
            return Ok(());
        };
        while (self.admitted.front()).is_some_and(|&at| now.saturating_duration_since(at) >= MINUTE) {
            self.admitted.pop_front();
        }
        // Past a lowered limit, more than the oldest has to leave first.
        if let Some(blocking) = (self.admitted.len() as u64).checked_sub(most) {
            let free = self.admitted[blocking as usize] + MINUTE;
            return Err(Full::Minute {
                wait: free.saturating_duration_since(now),
            });
        }
        self.admitted.push_back(now);
        Ok(())
    }
}

impl Place {
    /// Takes the request out of its minute: it was refused after all.
    pub(crate) fn withdraw(&self) {
        let mut taken = lock(&self.key.0);
        if let Some(at) = taken.admitted.iter().rposition(|at| *at == self.admitted) {
            taken.admitted.remove(at);
        }
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        if self.running {
            lock(&self.key.0).running -= 1;
        }
    }
}

#[cfg(test)]
mod tests;
