//! Select the Jev wire operation without opening an ordinary private Chat attempt.

use super::*;

struct JevRoute {
    candidate: Arc<ProviderCandidate>,
    upstream: String,
    state: String,
}

impl Run<'_> {
    pub(super) async fn judge(&self, model: &str, pinned: &[Arc<ck_provider::credential::Credential>]) -> Option<f64> {
        let task = model_router::last_user_text(&self.call.body);
        if task.is_empty() || self.owner_ended() {
            return None;
        }
        let jev = self.jev_routes(model, pinned);
        if jev.is_empty() {
            self.judge_chat(model, &task).await
        } else {
            self.judge_system_one(&task, jev).await
        }
    }

    // Apply pinned provider policy before recognizing the protocol, but do not let
    // live unavailability turn a registered Jev judge into a Chat request.
    fn jev_routes(&self, model: &str, pinned: &[Arc<ck_provider::credential::Credential>]) -> Vec<JevRoute> {
        let policy = &self.config.routing.providers;
        let (route, targets) = candidate::route_match(&self.registry, pinned, model, &self.config.load_balancers);
        build_candidates(
            &self.registry,
            self.aliases,
            pinned,
            &route,
            targets.as_deref(),
            &self.rules,
            None,
        )
        .iter()
        .filter(|candidate| !balance::excludes_direct(policy, candidate.as_ref(), model))
        .filter_map(|candidate| {
            let (aliases, _) = registry::execution_models(self.aliases, &candidate.credential, &candidate.route_model);
            let pooled = aliases.len() > 1;
            let upstream = aliases.into_iter().next()?;
            if !upstream.go_lower().starts_with("jev")
                || self
                    .registry
                    .registered_judge_wire(&candidate.credential, &candidate.route_model, &upstream)
                    .is_none()
            {
                return None;
            }
            let state = registry::state_model(&candidate.model, &candidate.route_model, &upstream, pooled);
            Some(JevRoute {
                candidate: candidate.clone(),
                upstream,
                state,
            })
        })
        .collect()
    }

    fn jev_live(&self, route: &JevRoute) -> bool {
        let candidate = route.candidate.as_ref();
        let selector = self.rt.control.selector();
        let now = Instant::now();
        self.priced(candidate, &route.upstream)
            && self.rt.store.can_dispatch(&candidate.credential)
            && !selector.blocked(candidate, &candidate.model, now)
            && (candidate.model == route.state || !selector.blocked(candidate, &route.state, now))
    }

    async fn judge_system_one(&self, task: &str, mut jev: Vec<JevRoute>) -> Option<f64> {
        let policy = &self.config.routing.providers;
        jev.retain(|route| {
            route
                .candidate
                .credential
                .attributes
                .get("base_url")
                .is_some_and(|url| !url.trim().is_empty())
                && self.jev_live(route)
        });
        jev.sort_by_key(|route| std::cmp::Reverse(balance::rank(policy, route.candidate.as_ref())));
        let deadline = tokio::time::Instant::now() + JUDGE_TIMEOUT;
        let count = jev.len();
        for (index, route) in jev.into_iter().enumerate() {
            let now = tokio::time::Instant::now();
            let share = deadline.saturating_duration_since(now) / (count - index) as u32;
            if share.is_zero() || self.owner_ended() {
                break;
            }
            if !self.jev_live(&route) {
                continue;
            }
            // The requester owns the exchange directly; cancellation drops the transport
            // without leaving a detached producer or a scheduling/usage scope to settle.
            let exchange = ck_provider::system_one::difficulty(
                &route.candidate.credential,
                &self.config,
                &route.upstream,
                task,
                (INSTRUCTIONS, &CRITERIA),
                REPLY_LIMIT,
            );
            let grade = tokio::select! {
                biased;
                _ = cancelled(self.cancel.as_ref()) => return None,
                _ = self.rt.response_shutdown.cancelled() => return None,
                _ = tokio::time::sleep_until(now + share) => None,
                grade = exchange => grade,
            };
            if let Some(grade) = grade {
                return Some(grade.clamp(0.0, model_router::TOP_DIFFICULTY));
            }
        }
        if !self.owner_ended() {
            tracing::warn!("model router: System One judge gave no grade; using request signals");
        }
        None
    }
}
