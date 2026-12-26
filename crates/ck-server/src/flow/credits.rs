//! The Antigravity credits fallback, once a request's retry rounds are over.

use ck_data_control::select::{Pick, balance};
use ck_provider::antigravity_credits as credits;
use ck_provider::executors::Readiness;

use super::*;

impl Run<'_> {
    /// A Claude-model request that
    /// ended on quota or with nothing selectable is sent once more per Antigravity
    /// credential in its scope, in credits-hint order, with credits enabled.
    pub(super) async fn exhausted_or_credits(
        &mut self,
        routed: &Arc<Routed>,
        failure: Paired<Failure>,
        upstream: Option<(Paired<ExecError>, String)>,
    ) -> AttemptOutcome {
        let outcome = self.exhausted(failure, upstream);
        if !self.wants_credits(&routed.route, &outcome) {
            return outcome;
        }
        let candidates = self.current(&routed.route);
        let ids = candidates
            .iter()
            .filter(|c| c.credential.provider.trim().eq_ignore_ascii_case("antigravity"))
            .filter(|c| !balance::out_of_scope(&self.routing.providers, &***c, &routed.route.model))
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
                .models(
                    lease,
                    &target.models,
                    &target.selection_model,
                    target.models.len() > 1,
                    target.shown.as_deref(),
                    &mut false,
                )
                .await;
            if let Tried::Done(response) = tried {
                self.selected = Some(entry);
                return AttemptOutcome::Committed(response);
            }
        }
        outcome
    }

    /// Whether the request qualifies. A private judge gets no attempt beyond its own, and a
    /// token count none at all (Go's `ExecuteCount` has no credits fallback).
    fn wants_credits(&self, route: &RouteMatch, outcome: &AttemptOutcome) -> bool {
        let (AttemptOutcome::Stop(failure) | AttemptOutcome::Exhausted(failure)) = outcome else {
            return false;
        };
        !self.warms_up()
            && credits::enabled(&self.config)
            && !self.private
            && self.call.protocol.operation() != Operation::CountTokens
            && route.model.go_lower().contains("claude")
            && match &failure.error {
                Failure::Exec(error) => matches!(classify::go_status(error), 429 | 503),
                Failure::Cooldown { .. } | Failure::Unavailable { .. } => true,
                _ => false,
            }
    }

    /// A lease on
    /// credential `id` outside selection, which answers no cooldown window or probe. `None`
    /// when the credential is gone or cannot be prepared; no result is recorded.
    async fn credits_lease(&mut self, routed: &Arc<Routed>, id: &str) -> Option<Lease> {
        let find = |run: &mut Self| {
            let current = run.current(&routed.route);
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
