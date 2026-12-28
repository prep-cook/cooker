//! What a live session's responses are admitted under and charged to.
//!
//! Each `response.create` is a new request of the client key: past the key's limit or its
//! requests per minute it is refused, while a response under way finishes. It takes no place of
//! the requests at once, because the session has one. A finished response is charged when its
//! usage arrives, so the next admission counts it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::observability::model_prices::NO_PRICE;
use crate::observability::usage_costs::Counts;
use ck_data_control::{Outcome, Refused, RequestContext};
use ck_provider::codec::live::Refusal;
use ck_provider::credential::Credential;
use ck_provider::usage_snapshot::{CanonicalUsage, Usage};
use ck_quota::Charge;
use futures_util::future::BoxFuture;

use super::super::client_key::Issuer;
use crate::Runtime;
use crate::net::access;

pub(in super::super) struct Meter {
    rt: Arc<Runtime>,
    issuer: Issuer,
    credential: Arc<Credential>,
    /// Empty for a sideband, whose call owns the usage.
    model: String,
    state: Mutex<State>,
}

struct State {
    /// The admission that usage is charged to: the session's own, then that of the last
    /// `response.create`.
    admitted: Arc<RequestContext>,
    charged: HashMap<String, Charged>,
}

#[derive(Default)]
struct Charged {
    tokens: u64,
    /// Keep the actual quote so closing the session never reprices a finished response.
    quote: Option<Counts>,
}

impl Charged {
    fn increase(&mut self, report: &CanonicalUsage, price: bool, quote: impl FnOnce() -> Counts) -> Option<(u64, u64)> {
        let Charge::Reported(tokens) = Charge::of(Some(ck_quota::Usage {
            total: report.total_tokens,
            input: report.input_tokens,
            output: report.output_tokens,
        })) else {
            return None;
        };
        let increase = tokens.saturating_sub(self.tokens);
        self.tokens += increase;
        let mut cost_nano_usd = 0;
        if price && increase > 0 {
            let mut next = quote();
            let prior = self.quote.map_or(0, |q| q.cost_nano_usd);
            cost_nano_usd = next.cost_nano_usd.saturating_sub(prior);
            next.cost_nano_usd = prior + cost_nano_usd;
            self.quote = Some(next);
        }
        Some((increase, cost_nano_usd))
    }
}

impl Meter {
    pub fn new(
        rt: &Arc<Runtime>,
        issuer: Issuer,
        admitted: Arc<RequestContext>,
        credential: Arc<Credential>,
        model: &str,
    ) -> Arc<Self> {
        Arc::new(Self {
            rt: rt.clone(),
            issuer,
            credential,
            model: model.to_owned(),
            state: Mutex::new(State {
                admitted,
                charged: HashMap::new(),
            }),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns once the session's client key opens nothing any more.
    pub fn key_ended(&self) -> BoxFuture<'static, ()> {
        Box::pin(self.issuer.clone().ended(self.rt.clone()))
    }

    /// Admits one more response of the session as a new request of its key.
    pub fn admit(&self) -> Result<(), Refusal> {
        let refusal = |code, message| Refusal {
            code,
            message,
            param: None,
        };
        let config = self.rt.config();
        let record = self
            .issuer
            .record(&config)
            .ok_or(refusal("invalid_api_key", "The API key is no longer valid."))?;
        let admitted = self.rt.control.admit_within(record).map_err(|refused| match refused {
            Refused::Busy(_) => refusal("server_busy", "Too many requests are in flight; retry later."),
            Refused::Full(full) => refusal("rate_limit_exceeded", access::full(full).0),
            Refused::Quota { reason, .. } => {
                let error = crate::inference::errors::Refusal::quota(reason);
                refusal(error.code, error.message)
            }
        })?;
        if admitted.cost_limited() && !self.model.is_empty() && !self.priced(&self.model) {
            admitted.withdraw();
            return Err(refusal("model_not_allowed", NO_PRICE));
        }
        self.lock().admitted = Arc::new(admitted);
        Ok(())
    }

    /// Charges a response or transcription that the session just reported. A report
    /// without an id replaces the one before it, so [`Self::settle`] charges the last.
    pub fn charge(&self, scope: Option<&str>, report: &CanonicalUsage) {
        let Some(scope) = scope.filter(|_| !self.model.is_empty()) else {
            return;
        };
        let mut state = self.lock();
        let admitted = state.admitted.clone();
        let charged = state.charged.entry(scope.to_owned()).or_default();
        let usage = charged.increase(report, admitted.cost_limited(), || self.quote(Some(scope), report));
        drop(state);
        if let Some((tokens, cost)) = usage
            && (tokens > 0 || cost > 0)
        {
            let attempt = self.rt.control.attempt(&admitted, 1, ());
            self.rt.control.complete(attempt.completion, Some(total(tokens)), cost);
        }
    }

    fn quote(&self, scope: Option<&str>, report: &CanonicalUsage) -> Counts {
        let config = self.rt.config();
        self.rt.costs.with_prices(&config, |list| {
            self.rt
                .costs
                .quote(&config, list, &self.credential, &self.model, (scope, report))
        })
    }

    fn priced(&self, model: &str) -> bool {
        self.rt.costs.priced(&self.rt.config(), &self.credential, model)
    }

    /// The reader keeps the last report per scope. Charge only what was not charged on arrival.
    pub fn settle(&self, facts: &super::Facts, usage: &Usage) -> Outcome {
        let mut state = self.lock();
        let own = usage.attempt().map(|report| (None, report));
        let scoped = usage.scoped().map(|(scope, report)| (Some(scope), report));
        let mut counts = Counts::default();
        let mut debit = None;
        let mut cost = 0_u64;
        let mut reported = false;
        for (scope, report) in own.into_iter().chain(scoped) {
            reported = true;
            let charged = state.charged.entry(scope.unwrap_or_default().to_owned()).or_default();
            let quote = || self.quote(scope, report);
            if let Some((tokens, extra)) = charged.increase(report, true, quote) {
                debit = Some(debit.unwrap_or(0_u64).saturating_add(tokens));
                cost = cost.saturating_add(extra);
            }
            counts.add(&charged.quote.unwrap_or_else(quote));
        }
        let admitted = state.admitted.clone();
        drop(state);
        if reported {
            self.rt
                .costs
                .record(&self.credential, facts.request.record(), &facts.model, counts);
        }
        let attempt = self.rt.control.attempt_under(&facts.request, &admitted, 1, ());
        self.rt.control.complete(attempt.completion, debit.map(total), cost)
    }
}

fn total(tokens: u64) -> ck_quota::Usage {
    ck_quota::Usage {
        total: Some(tokens),
        ..Default::default()
    }
}
