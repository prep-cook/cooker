//! One request's run over its candidates: retry rounds, selection, each candidate's models.

use std::collections::HashSet;
use std::ops::ControlFlow;

use ck_provider::executors::Executors;

use super::*;

/// One request's attempts.
pub(super) struct Run<'a> {
    pub(super) rt: &'a Arc<Runtime>,
    pub(super) request: &'a RequestContext,
    pub(super) admitted: &'a RequestContext,
    pub(super) routing: Arc<ck_config::routing::Routing>,
    pub(super) private: bool,
    pub(super) further_models: Vec<String>,
    /// The image body can omit the model even when routing supplies a default.
    pub(super) image_model: Option<String>,
    pub(super) router_tokens: Option<usize>,
    pub(super) upload: &'a Arc<Upload>,
    pub(super) call: &'a Arc<Call>,
    /// The configuration this request runs with.
    pub(super) config: Arc<Config>,
    /// The provider rules of the same publication.
    pub(super) rules: Arc<Rules>,
    /// The model registry of that configuration and the credential set.
    pub(super) registry: Arc<Registry>,
    /// The route's `load-balancers` targets.
    pub(super) targets: Option<Vec<ck_config::routing::Target>>,
    /// The candidates over the credential set of store epoch `epoch`.
    pub(super) candidates: Arc<[Arc<ProviderCandidate>]>,
    pub(super) credentials: Option<Arc<Vec<Arc<ck_provider::credential::Credential>>>>,
    pub(super) epoch: u64,
    /// The derived session of the request.
    pub(super) derived_session: Option<String>,
    /// The OAuth alias table of the request's configuration.
    pub(super) aliases: &'a HashMap<String, Vec<registry::OAuthAlias>>,
    /// The codec request ID of every stream of the request.
    pub(super) request_id: LocalId,
    pub(super) include_usage: bool,
    /// The client's document until an attempt takes it; later attempts rebuild it from the
    /// request stream (`rebuild`).
    pub(super) owned: Option<OwnedRequest>,
    pub(super) turn: Option<Turn>,
    pub(super) cancel: Option<CancellationToken>,
    /// The last attempt's number.
    pub(super) number: u32,
    /// The entry of the last selected candidate.
    pub(super) selected: Option<String>,
    /// The trace ID of the last selected credential.
    pub(super) trace: Option<HeaderValue>,
}

impl Drop for Run<'_> {
    fn drop(&mut self) {
        // No further attempt can start, even on cancellation. The finalizer and client
        // readers still protect the exchange until settlement and delivery end.
        self.upload.0.allocator().finish(Terminal::Done);
    }
}

/// What one selected candidate came to.
pub(super) enum Tried {
    Storage(errors::Refusal),
    /// Committed: the client's response.
    Done(Response),
    Judged(Option<u32>),
    /// Terminal for the whole request.
    Stop(Paired<ExecError>),
    /// Failed over; try the next candidate.
    Next(Paired<ExecError>),
    /// Dispatch did not start because the chosen credential changed or was revoked.
    Reselect,
    /// Every model of this candidate refused the request before sending; try the next.
    Skip(ExecError),
}

/// What one attempt came to. The lease comes back with
/// every failure; a committed attempt's went to its finalizer.
pub(super) enum Ran {
    Repair(Lease),
    Committed(Response),
    Judged(Option<u32>, u16),
    Unavailable,
    Failed(ExecError, Lease, Option<CountRejection>),
    Stop(ExecError, Lease),
    Skip(ExecError, Lease),
}

pub(super) enum AttemptOutcome {
    Storage(errors::Refusal),
    Committed(Response),
    Judged(Option<u32>),
    Stop(Paired<Failure>),
    Exhausted(Paired<Failure>),
}

/// What one candidate is asked for.
pub(super) struct UpstreamModels {
    pub(super) route_model: String,
    /// The upstream models with their configured rows; more than one is an alias pool.
    pub(super) models: Vec<(String, Option<usize>)>,
    pub(super) selection_model: String,
    /// A force-mapped alias, which the client sees as the response model.
    pub(super) shown: Option<String>,
}

/// The state of one request's retry rounds.
struct Rounds {
    route: RouteMatch,
    exclude: Vec<String>,
    /// The latest failure that reached an upstream, which wins over later selection failures.
    upstream: Option<(Paired<ExecError>, String)>,
    /// This round's last failure.
    last: Option<Paired<ExecError>>,
    /// A destination refusal answers only when no candidate failed after sending.
    skipped: Option<ExecError>,
    /// The credentials this round counts against the request's attempt limit.
    attempted: Vec<String>,
    /// Quota refusals survive retry rounds even when cooling is disabled.
    refused: HashSet<String>,
}

impl Rounds {
    /// The round's error decides retries: an attempt error when there was one, else
    /// the selection failure.
    fn error(&mut self, pick_failure: Option<Failure>, route: &RouteMatch) -> Paired<Failure> {
        let failure = self.last.take().or_else(|| self.skipped.take().map(Into::into));
        match (failure, pick_failure) {
            (Some(error), _) => error.failure(),
            (None, Some(failure)) => failure.into(),
            (None, None) => Failure::Unavailable {
                code: "auth_not_found",
                providers: route.providers.clone(),
                model: route.model.clone(),
                cause: None,
                retry_after: None,
            }
            .into(),
        }
    }

    fn next(&mut self) {
        self.route.retry_round += 1;
        self.exclude.clear();
        self.skipped = None;
        self.attempted.clear();
    }
}

/// The failure of a pick that found no candidate for `route`.
fn pick_failure(error: AcquireError, route: &RouteMatch) -> Failure {
    match error {
        AcquireError::Cooldown { wait, cause } => {
            let provider = if route.providers.len() == 1 {
                route.providers[0].clone()
            } else {
                String::new()
            };
            Failure::Cooldown {
                model: route.model.clone(),
                provider,
                wait,
                cause,
            }
        }
        AcquireError::Unavailable { retry_after, cause } => Failure::Unavailable {
            code: if retry_after.is_some() {
                "auth_unavailable"
            } else {
                "auth_not_found"
            },
            providers: route.providers.clone(),
            model: route.model.clone(),
            cause,
            retry_after,
        },
    }
}

/// Sets `Retry-After` to `seconds`, unless the answer already passes on an upstream's own
/// figure that is no later (a direct error does).
pub(super) fn retry_no_later(headers: &mut axum::http::HeaderMap, seconds: u64) {
    use axum::http::header::RETRY_AFTER;
    let theirs = headers.get(RETRY_AFTER);
    // A date is not compared: the upstream's stays.
    let sooner = |v: &HeaderValue| v.to_str().is_ok_and(|v| v.parse().is_ok_and(|v: u64| seconds < v));
    if theirs.is_none_or(sooner) {
        headers.insert(RETRY_AFTER, seconds.into());
    }
}

/// The status of a round's error, if it allows another round.
fn retry_status(error: &Failure) -> Option<u16> {
    match error {
        Failure::Exec(e) => {
            (classify::is_retry_round(e) && !classify::is_request_invalid(e)).then(|| classify::go_status(e))
        }
        Failure::Cooldown { .. } => Some(429),
        Failure::Unavailable {
            retry_after: Some(_), ..
        } => Some(503),
        _ => None,
    }
}

impl Run<'_> {
    /// The attempt loop of one Chat request: rounds of
    /// selection and attempts until one commits, a failure stops the request, or no round
    /// remains; then the round's error, preferring the latest one that reached an upstream.
    pub(super) async fn attempts(&mut self, routed: &Arc<Routed>, direct_explicit: bool) -> AttemptOutcome {
        let eager_affinity = direct_explicit && self.call.protocol.operation() != Operation::CountTokens;
        let mut rounds = Rounds {
            route: routed.route.clone(),
            exclude: Vec::new(),
            upstream: None,
            last: None,
            skipped: None,
            attempted: Vec::new(),
            refused: HashSet::new(),
        };
        loop {
            let pick_failure = match self.round(routed, &mut rounds, eager_affinity).await {
                ControlFlow::Break(outcome) => return outcome,
                ControlFlow::Continue(failure) => failure,
            };
            let round_error = rounds.error(pick_failure, &routed.route);
            let wait = retry_status(&round_error.error)
                .filter(|_| !self.private)
                .and_then(|status| {
                    let candidates = self.current(&routed.route).unwrap_or_default();
                    self.rt.control.selector().retry_wait(
                        &self.routing,
                        &rounds.route,
                        &refs(&candidates),
                        status,
                        &rounds.attempted,
                        Instant::now(),
                    )
                });
            let Some(wait) = wait else {
                let outcome = self.exhausted(round_error, rounds.upstream);
                return self.exhausted_or_credits(routed, outcome, rounds.refused).await;
            };
            if !wait.is_zero()
                && let Some(terminal) = self.ended_within(jitter(wait, self.routing.max_retry_interval)).await
            {
                return AttemptOutcome::Stop(Failure::Exec(ended(terminal)).into());
            }
            rounds.next();
        }
    }

    /// Waits `wait` between two rounds. What ended the request meanwhile.
    async fn ended_within(&self, wait: std::time::Duration) -> Option<Terminal> {
        tokio::select! {
            _ = cancelled(self.cancel.as_ref()) => Some(Terminal::Cancelled),
            _ = self.rt.response_shutdown.cancelled() => Some(Terminal::Shutdown),
            _ = tokio::time::sleep(wait) => None,
        }
    }

    /// One round: picks candidates and tries each until one decides the request. Continues
    /// with the selection failure that ended the round, or `None` at the credential limit.
    async fn round(
        &mut self,
        routed: &Arc<Routed>,
        rounds: &mut Rounds,
        eager_affinity: bool,
    ) -> ControlFlow<AttemptOutcome, Option<Failure>> {
        let control = &self.rt.control;
        loop {
            if self.owner_ended() {
                let error = Failure::Exec(ended(Terminal::Cancelled));
                return ControlFlow::Break(AttemptOutcome::Stop(error.into()));
            }
            let limit = self.routing.max_retry_credentials;
            if limit > 0 && rounds.attempted.len() >= limit {
                return ControlFlow::Continue(None);
            }
            let Ok(candidates) = self.current(&routed.route) else {
                return ControlFlow::Continue(Some(Failure::Exec(candidates::no_price())));
            };
            let selection = ck_data_control::select::Selection {
                routing: &self.routing,
                route: &rounds.route,
                session: &routed.session,
                lcp: routed.lcp.as_ref(),
                exclude: &rounds.exclude,
            };
            let picked = match lease::pick_candidate(control.selector(), selection, &candidates, eager_affinity) {
                Ok(picked) => picked,
                Err(AcquireError::Unavailable { retry_after: None, .. })
                    if rounds.last.is_none() && prompt::owns_model(self.call) =>
                {
                    return ControlFlow::Break(AttemptOutcome::Stop(prompt::no_resolver().into()));
                }
                Err(error) => return ControlFlow::Continue(Some(pick_failure(error, &routed.route))),
            };
            let candidate = candidates[picked.index].clone();
            rounds.exclude.push(candidate.credential.id.clone());
            let previous = self.selected.replace(entry_name(&candidate).to_owned());
            let lease = Lease::new(
                control.clone(),
                self.rt.store.clone(),
                routed.clone(),
                candidate.clone(),
                picked,
                !eager_affinity,
            );
            if self.warms_up() && !Executors::upstream_socket(&candidate.credential) {
                return ControlFlow::Break(AttemptOutcome::Committed(self.warm_up()));
            }
            let lease = match self.prepare(lease).await {
                Ok(lease) => lease,
                Err(error) => {
                    self.selected = previous;
                    rounds.attempted.push(candidate.credential.id.clone());
                    rounds.last = Some(error.into());
                    continue;
                }
            };
            match self.try_candidate(lease, rounds).await {
                Some(Tried::Storage(reason)) => return ControlFlow::Break(AttemptOutcome::Storage(reason)),
                Some(Tried::Done(response)) => return ControlFlow::Break(AttemptOutcome::Committed(response)),
                Some(Tried::Judged(grade)) => return ControlFlow::Break(AttemptOutcome::Judged(grade)),
                Some(Tried::Stop(error)) => return ControlFlow::Break(AttemptOutcome::Stop(error.failure())),
                Some(Tried::Skip(error)) => rounds.skipped = Some(error),
                Some(Tried::Reselect) => {
                    // Nothing was sent: do not exclude the replacement revision or
                    // count this selection against the request's attempt limit.
                    rounds.exclude.pop();
                    self.selected = previous;
                }
                Some(Tried::Next(error)) => rounds.last = Some(error),
                None => {}
            }
        }
    }

    /// Tries the models of `lease`'s candidate and notes what reached an upstream. `None` when
    /// no model of it can be sent to now.
    async fn try_candidate(&mut self, lease: Lease, rounds: &mut Rounds) -> Option<Tried> {
        let candidate = lease.candidate.clone();
        let c = &candidate.credential;
        self.trace = crate::realtime::api::trace(c).or(self.trace.take());
        let mut target = self.upstream_models(&candidate, &rounds.route);
        let pooled = target.models.len() > 1;
        self.open_models(&candidate, &mut target, pooled);
        if target.models.is_empty() {
            return None;
        }
        let mut sent = false;
        let tried = self
            .models(lease, &target, pooled, &mut sent, &mut rounds.refused)
            .await;
        if sent {
            rounds.attempted.push(c.id.clone());
        }
        if let Tried::Next(error) = &tried
            && classify::upstream_attempted(&error.error)
        {
            rounds.upstream = Some((error.clone(), entry_name(&candidate).to_owned()));
        }
        Some(tried)
    }

    /// An alias pool rotates once per selection, and a model cooling on this account is skipped.
    fn open_models(&self, candidate: &ProviderCandidate, target: &mut UpstreamModels, pooled: bool) {
        let control = &self.rt.control;
        let route_model = target.route_model.as_str();
        if pooled {
            let c = &candidate.credential;
            let key = format!(
                "{}|{}|{}",
                c.id.trim().go_lower(),
                registry::provider_key(c),
                canonical_model(registry::strip_prefix(route_model, c)).go_lower()
            );
            let offset = control.next_pool_offset(&key, target.models.len());
            target.models.rotate_left(offset);
        }
        let now = Instant::now();
        target.models.retain(|(m, _)| {
            let state = registry::state_model(&target.selection_model, route_model, m, pooled);
            self.alias_admitted(candidate, m) && !control.selector().blocked(candidate, &state, now)
        });
    }

    pub(super) fn exhausted(
        &mut self,
        failure: Paired<Failure>,
        upstream: Option<(Paired<ExecError>, String)>,
    ) -> AttemptOutcome {
        if let Some((error, provider)) = upstream {
            if self.router_tokens.is_some() {
                self.selected = Some(provider);
            }
            return if self.router_tokens.is_some() && classify::is_request_invalid(&error.error) {
                AttemptOutcome::Stop(error.failure())
            } else {
                AttemptOutcome::Exhausted(error.failure())
            };
        }
        if matches!(&failure.error, Failure::Exec(error) if classify::is_request_invalid(error)) {
            AttemptOutcome::Stop(failure)
        } else {
            AttemptOutcome::Exhausted(failure)
        }
    }

    pub(super) fn render(&mut self, routed: &Routed, outcome: AttemptOutcome) -> Response {
        match outcome {
            AttemptOutcome::Storage(reason) => self.call.protocol.storage(reason),
            AttemptOutcome::Committed(response) => response,
            AttemptOutcome::Stop(failure) => failure.render(self),
            AttemptOutcome::Exhausted(failure) => {
                // A selection failure carries its own wait; an upstream's 429 gets the pool's.
                let limited = matches!(failure.error, Failure::Exec(_)) && failure.error.status() == 429;
                let mut response = failure.render(self);
                if limited && let Some(seconds) = self.recovery(routed) {
                    retry_no_later(response.headers_mut(), seconds);
                }
                response
            }
            AttemptOutcome::Judged(_) => unreachable!("private grade cannot be rendered publicly"),
        }
    }

    /// Whole seconds until a request arriving now would find an account, if it would find
    /// none now and one has a known recovery time. The round's own selection failure cannot
    /// tell: it leaves out the accounts that round tried.
    fn recovery(&mut self, routed: &Routed) -> Option<u64> {
        let candidates = self.current(&routed.route).ok()?;
        let selection = ck_data_control::select::Selection {
            routing: &self.routing,
            route: &routed.route,
            session: &routed.session,
            lcp: None,
            exclude: &[],
        };
        let selector = self.rt.control.selector();
        let error = selector.can_pick(selection, &refs(&candidates), Instant::now()).err()?;
        pick_failure(error, &routed.route).retry_after()
    }

    /// The attempts of one selected candidate: its
    /// upstream models in turn, each its own attempt; a failure ends the candidate when it
    /// stops the request, is the last model, or cools the whole credential.
    pub(super) async fn models(
        &mut self,
        mut lease: Lease,
        target: &UpstreamModels,
        pooled: bool,
        sent: &mut bool,
        refused: &mut HashSet<String>,
    ) -> Tried {
        let models = &target.models;
        let route_model = lease.candidate.route_model.clone();
        let mut last = None;
        let mut skip = None;
        let mut refreshed = false;
        for (i, (upstream, row)) in models.iter().enumerate() {
            let state = registry::state_model(&target.selection_model, &route_model, upstream, pooled);
            lease.execution_model = state.clone();
            let ask = Ask {
                upstream,
                row: *row,
                shown: target.shown.as_deref(),
                repair: false,
            };
            let (error, rejection) = match self.attempt_model(lease, ask, &mut refreshed, sent).await {
                Ran::Repair(_) => return Tried::Stop(defective().into()),
                Ran::Committed(response) => return Tried::Done(response),
                Ran::Judged(grade, _) => return Tried::Judged(grade),
                Ran::Unavailable => {
                    return last
                        .map(Tried::Next)
                        .or_else(|| skip.map(Tried::Skip))
                        .unwrap_or(Tried::Reselect);
                }
                Ran::Stop(error, stopped) => {
                    if !stopped.started
                        && let Some(reason) = errors::Refusal::storage(&error)
                    {
                        self.number -= 1;
                        return Tried::Storage(reason);
                    }
                    self.release_stopped(stopped, &error);
                    return Tried::Stop(error.into());
                }
                Ran::Skip(error, skipped) => {
                    lease = skipped;
                    if i + 1 < models.len() {
                        skip = Some(error);
                        continue;
                    }
                    return last.map_or(Tried::Skip(error), Tried::Next);
                }
                Ran::Failed(error, failed, rejection) => {
                    lease = failed;
                    (error, rejection)
                }
            };
            let (outcome, stop) = self.verdict(&lease, upstream, &error);
            if matches!(&outcome, Selected::Failure(f) if f.quota_exhausted) {
                refused.insert(lease.candidate.credential.id.clone());
            }
            // A credential-wide quota ends this credential's model pool.
            let last_here = stop || i + 1 == models.len() || classify::credential_scoped(&error);
            let error = Paired {
                error,
                neutral: rejection.filter(|_| matches!(&outcome, Selected::Neutral(_))),
            };
            if last_here {
                lease.complete(outcome);
                return if stop { Tried::Stop(error) } else { Tried::Next(error) };
            }
            lease.note(&state, &outcome);
            last = Some(error);
        }
        Tried::Next(last.expect("at least one model was attempted"))
    }

    /// The attempts at one model: a second one without the native reference its upstream did not
    /// confirm, and one more with a refreshed credential.
    pub(super) async fn attempt_model(
        &mut self,
        mut lease: Lease,
        mut ask: Ask<'_>,
        refreshed: &mut bool,
        sent: &mut bool,
    ) -> Ran {
        loop {
            match self.attempt(lease, ask, sent).await {
                Ran::Repair(held) if !ask.repair => {
                    lease = held;
                    ask.repair = true;
                }
                // Once per credential, after the refused attempt was settled.
                Ran::Failed(error, mut held, rejection) if !*refreshed && classify::is_unauthorized(&error) => {
                    *refreshed = true;
                    if !self.refresh_refused(&mut held).await {
                        return Ran::Failed(error, held, rejection);
                    }
                    lease = held;
                }
                result => return result,
            }
        }
    }

    /// Ends the lease of an attempt that stopped the request. One that its own client or shutdown
    /// ended has no result: its lease drops as `Cancelled`.
    pub(super) fn release_stopped(&self, stopped: Lease, error: &ExecError) {
        if stopped.started && !owner_stopped(error) {
            let classified = candidate::classify(error, &stopped.candidate.credential, &self.rules);
            stopped.complete(Selected::Neutral(classified));
        }
    }

    /// What a failed attempt means for its credential, and whether it stops the request.
    pub(super) fn verdict(&self, lease: &Lease, upstream: &str, error: &ExecError) -> (Selected, bool) {
        let credential = &lease.candidate.credential;
        let action = self.rules.error_action(credential, error);
        // A missing operation endpoint is not evidence that the credential should cool.
        let operation = self.call.protocol.operation();
        let trigger = operation == Operation::Generate
            && self.call.protocol.format() == Format::OpenAIResponse
            && credential.provider == ck_provider::xai::PROVIDER
            && (self.call.socket.is_none() || self.router_tokens.is_some() || !Executors::upstream_socket(credential))
            && ck_provider::xai_exec::is_compaction_trigger(&self.call.body);
        let compact = (operation == Operation::Compact || trigger).then(|| classify::compact_class(error));
        let counting = operation == Operation::CountTokens;
        // A tokenizer refusal says nothing about whether generation will work.
        let neutral = (counting && credential.provider == ck_provider::xai::PROVIDER)
            || (!action.force_cooldown
                && (compact == Some(classify::CompactClass::Unsupported)
                    || (counting && classify::is_count_endpoint_missing(error, upstream))));
        let classified = candidate::classify(error, credential, &self.rules);
        let outcome = if neutral {
            Selected::Neutral(classified)
        } else {
            Selected::Failure(classified)
        };
        let stop =
            if lease.job_submitted || self.private || self.call.protocol.is_deferred() || self.call.job_pin.is_some() {
                // A sent job operation must not be replayed against another target.
                true
            } else if action.matched {
                action.stop
            } else if let Some(class) = compact {
                class == classify::CompactClass::ClientFault
            } else {
                classify::is_request_invalid(error)
            };
        (outcome, stop)
    }
}
