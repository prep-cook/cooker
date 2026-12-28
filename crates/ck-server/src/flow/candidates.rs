//! Which candidates a pick chooses from and which upstream models each serves.

use super::*;

pub(super) fn no_price() -> ExecError {
    ExecError::local(403, FailureScope::Request, crate::observability::model_prices::NO_PRICE)
}

impl Run<'_> {
    pub(super) fn priced(&self, candidate: &ProviderCandidate, alias: &str) -> bool {
        if !self.admitted.cost_limited() || self.call.job_pin.is_some() {
            return true;
        }
        let c = &candidate.credential;
        let config = self.rt.config();
        let priced = |model: &str| self.rt.costs.priced(&config, c, model);
        if let Some(requested) = &self.image_model
            && c.provider == "codex"
        {
            let (main, tool) = ck_provider::codex_images::priced_models(&self.config, c, requested, alias);
            return priced(&main) && tool.as_deref().is_none_or(priced);
        }
        priced(alias) && self.further_models.iter().all(|model| priced(model))
    }

    /// The candidates a pick chooses from: the store's current credentials that the
    /// request's registry admits for its route. They are rebuilt with the
    /// request's registry, aliases and rules whenever the credential set changed, so a
    /// removed, disabled or re-tokened credential is never sent to from an earlier copy, and
    /// a credential whose grant blocks it or whose suspension is being
    /// recorded is left out.
    pub(super) fn current(&mut self, route: &RouteMatch) -> Result<Vec<Arc<ProviderCandidate>>, ()> {
        let store = &self.rt.store;
        if store.epoch() != self.epoch {
            let (epoch, credentials) = store.epoch_snapshot();
            self.candidates = build_candidates(
                &self.registry,
                self.aliases,
                &credentials,
                route,
                self.targets.as_deref(),
                &self.rules,
                self.call.job_pin.as_deref(),
            );
            self.credentials = self.call.observation.as_ref().map(|_| Arc::new(credentials));
            self.epoch = epoch;
        }
        // Baseline WithDisallowFreeAuth: never pick a free Codex plan for a gpt-image tool model.
        let disallow_free = matches!(self.call.protocol, Protocol::Image { .. })
            && crate::inference::images::is_codex_tool_model(&self.call.model);
        // `soonest-reset` ranks by the quota windows the executors last observed.
        let ranked = self.routing.strategy == ck_config::routing::Strategy::SoonestReset;
        let mut candidates: Vec<_> = self
            .candidates
            .iter()
            .filter(|c| {
                let credential = &c.credential;
                self.router_admits(c, route)
                    && codex_alpha::admits(self.call.protocol, self.rt, &self.config, credential)
                    && !(store.grant_blocks(credential)
                        || store.suspending(credential)
                        || disallow_free
                            && credential.provider.trim().eq_ignore_ascii_case("codex")
                            && credential
                                .attributes
                                .get("plan_type")
                                .is_some_and(|plan| plan.trim().eq_ignore_ascii_case("free")))
            })
            .cloned()
            .map(|mut c| {
                if ranked {
                    let windows = self.rt.executors.windows(&c.credential);
                    Arc::make_mut(&mut c).windows = windows;
                }
                c
            })
            .collect();
        if self.admitted.cost_limited() && !candidates.is_empty() {
            let now = Instant::now();
            let upstream = self.rt.control.selector().upstream();
            candidates.retain_mut(|c| {
                let target = self.upstream_models(c, route);
                let pooled = target.models.len() > 1;
                let mut cooling = None;
                for (model, _) in target.models {
                    if !self.alias_admitted(c, &model) || !self.priced(c, &model) {
                        continue;
                    }
                    if !pooled {
                        return true;
                    }
                    let Some(wait) = upstream.wait(&c.credential.id, &model, now) else {
                        return true;
                    };
                    if cooling.as_ref().is_none_or(|(best, _)| wait < *best) {
                        cooling = Some((wait, model));
                    }
                }
                // The pool itself has no cooldown. Select on its first priced model to reopen.
                if let Some((_, model)) = cooling {
                    Arc::make_mut(c).model = model;
                    return true;
                }
                false
            });
            if candidates.is_empty() {
                return Err(());
            }
        }
        Ok(candidates)
    }

    /// The upstream models `candidate` serves `route` with.
    pub(super) fn upstream_models(&self, candidate: &ProviderCandidate, route: &RouteMatch) -> UpstreamModels {
        let c = &candidate.credential;
        let route_model = if self.router_tokens.is_some() {
            router::attempt_model(candidate, route).into_owned()
        } else {
            candidate.route_model.clone()
        };
        let (models, alias, selection_model) = if self.call.job_pin.is_some() {
            (
                vec![(route_model.clone(), None)],
                Default::default(),
                route_model.clone(),
            )
        } else {
            let (models, alias) = registry::execution_model_rows(self.aliases, c, &route_model);
            (models, alias, registry::selection_model(self.aliases, c, &route_model))
        };
        UpstreamModels {
            route_model,
            models,
            selection_model,
            shown: (alias.force_mapping && !alias.original_alias.is_empty()).then_some(alias.original_alias),
        }
    }
}

/// The candidates of `route` among `credentials`, without the usage windows a pick
/// ranks by ([`Run::current`]).
pub(super) fn build_candidates(
    registry: &Registry,
    aliases: &HashMap<String, Vec<registry::OAuthAlias>>,
    credentials: &[Arc<ck_provider::credential::Credential>],
    route: &RouteMatch,
    targets: Option<&[ck_config::routing::Target]>,
    rules: &Rules,
    job_pin: Option<&str>,
) -> Arc<[Arc<ProviderCandidate>]> {
    if let Some(id) = job_pin {
        // A poll uses its stored upstream model, not an alias that can later be remapped.
        return credentials
            .iter()
            .find(|c| c.id == id && c.provider == ck_provider::xai::PROVIDER)
            .map(|c| {
                Arc::new(ProviderCandidate::new(
                    c.clone(),
                    rules,
                    &route.model,
                    route.model.clone(),
                    Windows::default(),
                ))
            })
            .into_iter()
            .collect();
    }
    candidate::candidates(registry, aliases, credentials, route, targets, rules, &|_| {
        Windows::default()
    })
    .into_iter()
    .map(Arc::new)
    .collect()
}

/// The selection view of `candidates`; built per call, since it is not `Send` across an
/// `.await`.
pub(super) fn refs(candidates: &[Arc<ProviderCandidate>]) -> Vec<&dyn Candidate> {
    candidates.iter().map(|c| &**c as &dyn Candidate).collect()
}
