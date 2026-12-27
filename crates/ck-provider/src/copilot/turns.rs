//! The ids of the turns under way, so that the tool rounds of a turn are counted with the
//! request that opened it. A request does not carry them, so they are remembered here.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, PoisonError};

use uuid::Uuid;

/// The turns remembered, the oldest forgotten first. A forgotten one goes on under new ids.
pub(super) const KEPT: usize = 4096;

/// The ids Copilot counts a request under.
#[derive(Clone, Copy)]
pub(super) struct Ids {
    pub(super) interaction: Uuid,
    pub(super) task: Uuid,
    pub(super) session: Uuid,
}

/// The ids by turn name, and the names from the oldest to the newest.
#[derive(Default)]
pub(super) struct Turns(Mutex<(HashMap<Uuid, Ids>, VecDeque<Uuid>)>);

impl Turns {
    /// The ids of the turn `name`: new ones when a person's message `opens` it or it is not
    /// remembered. Without a `session` of the client's, a new turn has its own.
    pub(super) fn ids(&self, name: Uuid, opens: bool, session: Option<Uuid>) -> Ids {
        let mut kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (turns, order) = &mut *kept;
        if !opens && let Some(ids) = turns.get(&name) {
            return *ids;
        }
        let ids = Ids {
            interaction: Uuid::new_v4(),
            task: Uuid::new_v4(),
            session: session.unwrap_or_else(Uuid::new_v4),
        };
        if turns.insert(name, ids).is_none() {
            order.push_back(name);
            if order.len() > KEPT
                && let Some(oldest) = order.pop_front()
            {
                turns.remove(&oldest);
            }
        }
        ids
    }
}
