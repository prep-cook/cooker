//! The Antigravity credits fallback, once a request's retry rounds are over.

use std::collections::HashSet;

use ck_data_control::select::{Pick, balance};
use ck_provider::antigravity_credits as credits;
use ck_provider::executors::Readiness;

use super::*;

impl Run<'_> {
    /// After quota exhaustion, retry once per eligible account in credits-hint order.
    pub(super) async fn exhausted_or_credits(
        &mut self,
        routed: &Arc<Routed>,
        outcome: AttemptOutcome,
        mut refused: HashSet<String>,
    ) -> AttemptOutcome {
        if !matches!(outcome, AttemptOutcome::Exhausted(_)) || !self.wants_credits(&routed.route) {
            return outcome;
        }
        let candidates = self.current(&routed.route).unwrap_or_default();
        let upstream = self.rt.control.selector().upstream();
        let now = Instant::now();
        let ids = candidates
            .iter()
            .filter(|c| c.credential.provider.trim().eq_ignore_ascii_case("antigravity"))
            .filter(|c| !balance::out_of_scope(&self.routing.providers, &***c, &routed.route.model))
            .filter(|c| refused.contains(&c.credential.id) || upstream.quota_exhausted(&c.credential.id, &c.model, now))
            .map(|c| c.credential.id.as_str());
        for id in credits::order_candidates(ids) {
            let Some(lease) = self.credits_lease(routed, &id).await else {
                continue;
            };
            let target = self.upstream_models(&lease.candidate, &routed.route);
            let entry = entry_name(&lease.candidate).to_owned();
            // ponytail: a 401 inside a credits attempt retries with the refreshed credential,
            // which no longer carries the credits flag.
            let tried = self
                .models(lease, &target, target.models.len() > 1, &mut false, &mut refused)
                .await;
            match tried {
                Tried::Done(response) => {
                    self.selected = Some(entry);
                    return AttemptOutcome::Committed(response);
                }
                Tried::Stop(error) => return AttemptOutcome::Stop(error.failure()),
                _ => {}
            }
        }
        outcome
    }

    /// Whether the request qualifies. A private judge gets no attempt beyond its own, and a
    /// token count none at all.
    fn wants_credits(&self, route: &RouteMatch) -> bool {
        !self.warms_up()
            && credits::enabled(&self.config)
            && !self.private
            && self.call.protocol.operation() != Operation::CountTokens
            && route.model.go_lower().contains("claude")
    }

    /// A lease on
    /// credential `id` outside selection, which answers no cooldown window or probe. `None`
    /// when the credential is gone or cannot be prepared; no result is recorded.
    async fn credits_lease(&mut self, routed: &Arc<Routed>, id: &str) -> Option<Lease> {
        let find = |run: &mut Self| {
            let current = run.current(&routed.route).ok()?;
            current.into_iter().find(|c| c.credential.id == id)
        };
        let mut candidate = find(self)?;
        if self.rt.executors.readiness(&candidate.credential, &self.config) == Readiness::PrepareNow {
            self.rt
                .prepare_for_request(&candidate.credential, &self.config, false)
                .await
                .ok()?;
            candidate = find(self)?;
        }
        let control = self.rt.control.clone();
        let picked = Picked {
            index: 0,
            pick: Pick::Fresh,
            id: id.to_owned(),
            model: candidate.model.clone(),
            revision: candidate.credential.revision,
            generation: control.selector().upstream().outside_selection_generation(),
            // Stamped by each send.
            seq: 0,
            lcp: None,
        };
        let candidate = Arc::new(ProviderCandidate {
            credential: Arc::new(credits::request_on(&candidate.credential)),
            ..(*candidate).clone()
        });
        Some(Lease::new(
            control,
            self.rt.store.clone(),
            routed.clone(),
            candidate,
            picked,
            false,
        ))
    }
}
