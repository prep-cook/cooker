use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard, PoisonError};

// Tenant headers can produce arbitrarily many targets. An evicted target probes again.
const MAX_CONFIRMED: usize = 4096;

/// Process-local facts on whether the selected upstream target honours a reference,
/// independent of each retained turn and of the attempt's wire envelope.
#[derive(Default)]
pub struct Learned(Mutex<Targets>);

#[derive(Default)]
struct Targets {
    states: HashMap<[u8; 32], State>,
    confirmed: VecDeque<[u8; 32]>,
}

#[derive(PartialEq, Eq)]
enum State {
    InFlight,
    Confirmed,
    Ignores,
}

impl Learned {
    fn targets(&self) -> MutexGuard<'_, Targets> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn may_store(&self, target: [u8; 32]) -> bool {
        matches!(self.targets().states.get(&target), None | Some(State::Confirmed))
    }

    /// The first turn claims the target alone. A competing turn sends full history without
    /// storage. Turns on a confirmed target overlap, and each still checks its own answer.
    pub fn confirm(&self, target: [u8; 32]) -> Option<Confirmation<'_>> {
        let mut targets = self.targets();
        let probe = match targets.states.get(&target) {
            None => {
                targets.states.insert(target, State::InFlight);
                true
            }
            Some(State::Confirmed) => false,
            Some(State::InFlight | State::Ignores) => return None,
        };
        Some(Confirmation {
            learned: self,
            target,
            probe,
        })
    }
}

pub struct Confirmation<'a> {
    learned: &'a Learned,
    target: [u8; 32],
    // A turn that started on a confirmed target cannot release a later probe after eviction.
    probe: bool,
}

impl Confirmation<'_> {
    /// A target that ignored another turn's reference meanwhile stays ignored.
    pub fn confirmed(mut self) {
        if !self.probe {
            return;
        }
        self.probe = false;
        let mut targets = self.learned.targets();
        if targets.states.get(&self.target) == Some(&State::InFlight) {
            if targets.confirmed.len() == MAX_CONFIRMED {
                let oldest = targets.confirmed.pop_front().unwrap();
                targets.states.remove(&oldest);
            }
            targets.states.insert(self.target, State::Confirmed);
            targets.confirmed.push_back(self.target);
        }
    }

    pub fn ignored(mut self) {
        self.probe = false;
        let mut targets = self.learned.targets();
        if targets.states.insert(self.target, State::Ignores) == Some(State::Confirmed) {
            targets.confirmed.retain(|target| *target != self.target);
        }
    }
}

impl Drop for Confirmation<'_> {
    fn drop(&mut self) {
        if self.probe {
            let mut targets = self.learned.targets();
            if targets.states.get(&self.target) == Some(&State::InFlight) {
                targets.states.remove(&self.target);
            }
        }
    }
}

#[test]
fn the_oldest_confirmed_target_needs_a_new_probe_after_eviction() {
    let learned = Learned::default();
    let first = [0; 32];
    learned.confirm(first).unwrap().confirmed();
    let late = learned.confirm(first).unwrap();
    let dropped = learned.confirm(first).unwrap();
    let mut target = [0; 32];
    for n in 1..=MAX_CONFIRMED {
        target[..8].copy_from_slice(&(n as u64).to_le_bytes());
        learned.confirm(target).unwrap().confirmed();
    }
    let _recent = learned.confirm(target).unwrap();
    assert!(learned.confirm(target).is_some(), "recent turns can overlap");
    let probe = learned.confirm(first).unwrap();
    assert!(learned.confirm(first).is_none(), "the oldest target was evicted");
    // An older turn cannot finish or release the new probe.
    late.confirmed();
    drop(dropped);
    assert!(learned.confirm(first).is_none());
    probe.confirmed();
    assert!(learned.may_store(first));
}
