use std::{
    sync::{
        Condvar, Mutex, Weak,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};

use super::Inner;

pub(super) const DECAY_INTERVAL: Duration = Duration::from_secs(1);
const IDLE: u8 = 0;
const ARMED: u8 = 1;
const DIRTY: u8 = 2;

pub(crate) struct Schedule {
    stopped: Mutex<bool>,
    wake: Condvar,
    retention: AtomicU8,
    decay: AtomicU8,
    #[cfg(test)]
    pub(super) wait_hook: parking_lot::Mutex<Option<(bool, std::sync::mpsc::Sender<()>)>>,
}

impl Schedule {
    pub(crate) fn new() -> Self {
        Self {
            stopped: Mutex::new(false),
            wake: Condvar::new(),
            retention: AtomicU8::new(IDLE),
            // Pool::open has already seeded the resident free list.
            decay: AtomicU8::new(DIRTY),
            #[cfg(test)]
            wait_hook: parking_lot::Mutex::new(None),
        }
    }

    pub(super) fn admit(&self) {
        // Called after cache insertion. A pass disarms before looking in the cache; if its
        // new bound is already armed, it covers this admission as well (its key is no later).
        if self.retention.load(Ordering::Acquire) != ARMED {
            self.retention_dirty();
        }
    }

    pub(crate) fn retention_dirty(&self) {
        self.mark(&self.retention, false);
    }

    pub(crate) fn decay_dirty(&self) {
        self.mark(&self.decay, true);
    }

    fn mark(&self, lane: &AtomicU8, coalesce_armed: bool) {
        // An RMW, even for DIRTY -> DIRTY, orders the mutation against a worker claim.
        // Frame gains on an already timed lane need neither the wait mutex nor a wake.
        let mut state = lane.load(Ordering::Relaxed);
        while state == DIRTY || (coalesce_armed && state == ARMED) {
            match lane.compare_exchange_weak(state, DIRTY, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => return,
                Err(actual) => state = actual,
            }
        }
        let stopped = self.stopped.lock().unwrap();
        if !*stopped {
            let previous = lane.swap(DIRTY, Ordering::AcqRel);
            if previous != DIRTY && !(coalesce_armed && previous == ARMED) {
                self.wake.notify_one();
            }
        }
    }

    pub(super) fn stop(&self) {
        *self.stopped.lock().unwrap() = true;
        self.wake.notify_one();
    }

    #[cfg(test)]
    fn observe_test_wait(&self, timed: bool) {
        let mut hook = self.wait_hook.lock();
        if hook.as_ref().is_some_and(|(expected, _)| *expected == timed) {
            let (_, waiting) = hook.take().unwrap();
            let _ = waiting.send(());
        }
    }

    pub(super) fn run(&self, inner: Weak<Inner>) {
        let mut retention_at = None;
        let mut decay_at = Some(Instant::now() + DECAY_INTERVAL);
        let mut decay_retried = false;
        let mut stopped = self.stopped.lock().unwrap();
        while !*stopped {
            let now = Instant::now();
            let retain = self.retention.load(Ordering::Acquire) == DIRTY || retention_at.is_some_and(|at| at <= now);
            if retain {
                self.retention.swap(IDLE, Ordering::AcqRel);
            }
            if decay_at.is_none() && self.decay.load(Ordering::Acquire) == DIRTY {
                decay_at = Some(now + DECAY_INTERVAL);
            }
            let decay = decay_at.is_some_and(|at| at <= now);
            if !retain && !decay {
                let next = retention_at.into_iter().chain(decay_at).min();
                #[cfg(test)]
                self.observe_test_wait(next.is_some());
                stopped = match next {
                    Some(at) => {
                        self.wake
                            .wait_timeout(stopped, at.saturating_duration_since(now))
                            .unwrap()
                            .0
                    }
                    None => self.wake.wait(stopped).unwrap(),
                };
                continue;
            }
            // Claim only the observation that is due; a gain during it stays DIRTY.
            let first_observation = decay && self.decay.swap(ARMED, Ordering::AcqRel) == DIRTY;
            drop(stopped);
            let Some(inner) = inner.upgrade() else {
                break;
            };
            let (next_retention, panicked) = inner.maintain(retain, decay);
            drop(inner);
            stopped = self.stopped.lock().unwrap();
            if *stopped {
                break;
            }
            if retain {
                retention_at = next_retention;
                if retention_at.is_some() {
                    // A last-link release inside this pass may already have marked DIRTY.
                    let _ = self
                        .retention
                        .compare_exchange(IDLE, ARMED, Ordering::AcqRel, Ordering::Acquire);
                }
            }
            if decay {
                let retry = panicked && !decay_retried;
                decay_retried = retry;
                if retry && first_observation {
                    // The interrupted first observation still belongs to this cohort.
                    // Restore it for the bounded retry, without replacing a later gain.
                    let _ = self
                        .decay
                        .compare_exchange(ARMED, DIRTY, Ordering::AcqRel, Ordering::Acquire);
                }
                // A concurrent gain can win this exchange without taking the wait mutex.
                decay_at = if (first_observation && !panicked)
                    || retry
                    || self
                        .decay
                        .compare_exchange(ARMED, IDLE, Ordering::AcqRel, Ordering::Acquire)
                        .is_err()
                {
                    Some(Instant::now() + DECAY_INTERVAL)
                } else {
                    None
                };
            }
        }
    }
}
