// Source: prep-cook/cooker 546ca49d crates/ck-server/src/scheduling/scheduler.rs
// (Rotation :604-609; pick_unbound's provider grouping and cross-provider strategies
// :1155-1211; pick_within :1213-1292). The tier choice of pick_unbound (:1144-1154) moved to
// ck-data-control `balance`. Changes: members are `&dyn Member` (id, provider, weight and the
// usage-window snapshot instead of `Credential` and the `Ranks` closure), the rotation key is
// the route the caller passes (old `canonical_model(selection.model)`, account prefix
// included), and the new `Strategy::Random` picks uniformly in the tier.

use std::collections::HashMap;

use super::state::State;
use super::windows::probed;
use super::{Member, Strategy, canonical_model};

#[derive(Default)]
pub(crate) struct Rotation {
    last: String,
    weights: HashMap<String, i64>,
    current: HashMap<String, i64>,
}

impl State {
    /// Picks among `ready`, the available members of the highest tier, each with its
    /// provider key (old `pick_unbound` after the tier choice). `providers` is the request's
    /// provider order, `route` its rotation key. Never empty.
    pub(crate) fn distribute<'a>(
        &mut self,
        ready: &[&'a dyn Member],
        providers: &[String],
        route: &str,
        strategy: Strategy,
        rng: &mut fastrand::Rng,
    ) -> &'a dyn Member {
        let model = canonical_model(route).to_owned();
        let provider_keys = providers;
        let providers_key = provider_keys.join(",");
        let mut ready: Vec<&'a dyn Member> = ready.to_vec();
        ready.sort_by(|a, b| a.id().cmp(b.id()));
        // New (slice 2, owner 2026-11-19): uniform over the tier, no weights, no rotation
        // state; stickiness comes from the caller's bindings.
        if strategy == Strategy::Random {
            return ready[rng.usize(..ready.len())];
        }
        // Providers that have ready candidates, in the request's provider order.
        let mut groups: Vec<(&str, Vec<&'a dyn Member>)> = Vec::new();
        for provider in provider_keys
            .iter()
            .map(String::as_str)
            .chain(ready.iter().map(|c| c.provider()))
        {
            if groups.iter().any(|(p, _)| *p == provider) {
                continue;
            }
            let members: Vec<&'a dyn Member> = ready.iter().filter(|c| c.provider() == provider).copied().collect();
            if !members.is_empty() {
                groups.push((provider, members));
            }
        }
        if self.rotations.len() >= 4096 {
            self.rotations.clear();
            self.cursors.clear();
        }
        // Old `let picked = ..; Some(picked)` returns the block directly.
        if groups.len() == 1 {
            let (provider, members) = &groups[0];
            self.pick_within(provider, &model, members, strategy)
        } else {
            match strategy {
                // Random returned above.
                Strategy::Random | Strategy::FillFirst => groups[0].1[0],
                // Like fill-first: the first provider group, then its soonest reset.
                Strategy::SoonestReset => {
                    let (provider, members) = &groups[0];
                    self.pick_within(provider, &model, members, Strategy::SoonestReset)
                }
                Strategy::WeightedRoundRobin => {
                    let all: Vec<&'a dyn Member> = ready.clone();
                    self.pick_within(&providers_key, &model, &all, Strategy::WeightedRoundRobin)
                }
                Strategy::RoundRobin => {
                    // Go `pickMixed`: a cursor over provider segments sized by their ready
                    // counts, then that provider's own round-robin.
                    let total: usize = groups.iter().map(|(_, m)| m.len()).sum();
                    let cursor = self.cursors.entry((providers_key.clone(), model.clone())).or_default();
                    let slot = *cursor % total;
                    *cursor = slot + 1;
                    let mut start = 0;
                    let mut index = 0;
                    for (i, (_, members)) in groups.iter().enumerate() {
                        if slot < start + members.len() {
                            index = i;
                            break;
                        }
                        start += members.len();
                    }
                    let (provider, members) = &groups[index];
                    self.pick_within(provider, &model, members, Strategy::RoundRobin)
                }
            }
        }
    }

    pub(crate) fn pick_within<'a>(
        &mut self,
        scope: &str,
        model: &str,
        members: &[&'a dyn Member],
        strategy: Strategy,
    ) -> &'a dyn Member {
        let state = self.rotations.entry((scope.to_owned(), model.to_owned())).or_default();
        match strategy {
            // Random never reaches pick_within (see distribute).
            Strategy::Random | Strategy::FillFirst => members[0],
            Strategy::SoonestReset => {
                let probes = &mut self.probes;
                let ranked: Vec<_> = members
                    .iter()
                    .map(|c| {
                        let windows = *c.windows();
                        let order = windows.order(probed(probes.get(c.id()), windows.rolled_over));
                        (order, windows.rolled_over, *c)
                    })
                    .collect();
                let best = ranked.iter().map(|(order, ..)| *order).min().expect("members");
                // Equal ranks take turns.
                let tied: Vec<_> = ranked.iter().filter(|(o, ..)| *o == best).collect();
                let (order, rolled_over, picked) = *tied
                    .iter()
                    .find(|(.., c)| c.id() > state.last.as_str())
                    .copied()
                    .unwrap_or(tied[0]);
                if order.1 == 0 {
                    // Its one probe, spent whatever the answer: the next pick ranks it
                    // by what the answer reports, if anything.
                    let markers = probes.entry(picked.id().to_owned()).or_default();
                    if let Some(r) = rolled_over {
                        markers.insert(r.window, r.at);
                    }
                }
                state.last = picked.id().to_owned();
                picked
            }
            Strategy::RoundRobin => {
                let picked = members
                    .iter()
                    .find(|c| c.id() > state.last.as_str())
                    .copied()
                    .unwrap_or(members[0]);
                state.last = picked.id().to_owned();
                picked
            }
            Strategy::WeightedRoundRobin => {
                if members
                    .iter()
                    .any(|c| state.weights.get(c.id()).is_some_and(|w| *w != c.weight()))
                {
                    state.current.clear();
                }
                if state.weights.len() > 1024 || state.current.len() > 1024 {
                    state.weights.retain(|id, _| members.iter().any(|c| c.id() == id));
                    state.current.retain(|id, _| members.iter().any(|c| c.id() == id));
                }
                let mut total = 0i64;
                let mut best = i64::MIN;
                let mut picked = members[0];
                for c in members {
                    let w = c.weight();
                    state.weights.insert(c.id().to_owned(), w);
                    let current = state.current.entry(c.id().to_owned()).or_default();
                    *current = current.saturating_add(w);
                    total = total.saturating_add(w);
                    if *current > best {
                        best = *current;
                        picked = *c;
                    }
                }
                let current = state.current.get_mut(picked.id()).unwrap();
                *current = current.saturating_sub(total);
                picked
            }
        }
    }
}
