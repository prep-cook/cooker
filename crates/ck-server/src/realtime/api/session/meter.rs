//! What a live session's responses are admitted under and charged to.
//!
//! Each `response.create` is a new request of the client key: past the key's limit or its
//! requests per minute it is refused, while a response under way finishes. It takes no place of
//! the requests at once, because the session has one. A finished response is charged when its
//! usage arrives, so the next admission counts it.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::observability::model_prices::NO_PRICE;
use crate::observability::usage_costs::Counts;
use ck_data_control::{Outcome, Refused, RequestContext};
use ck_provider::codec::live::Refusal;
use ck_provider::credential::Credential;
use ck_provider::exec_session::Frame;
use ck_provider::usage_snapshot::{CanonicalUsage, Usage};
use ck_quota::Charge;

use super::super::{
    client_key::{Issuer, Watch},
    vad,
};
use crate::Runtime;
use crate::net::access;

pub(in super::super) struct Meter {
    rt: Arc<Runtime>,
    issuer: Issuer,
    credential: Arc<Credential>,
    model: String,
    state: Mutex<State>,
    pub initially_limited: bool,
    detection: vad::Detection,
}

struct State {
    /// Reports without a response ID belong to the session.
    admitted: Arc<RequestContext>,
    pending: VecDeque<Pending>,
    charged: HashMap<String, Charged>,
}

struct Pending {
    event_id: Option<String>,
    admitted: Arc<RequestContext>,
}

impl State {
    /// Starts name responses, not client events. Take the next admission only on first
    /// sight of the ID. Some upstreams send only the final event.
    fn scope(&mut self, scope: &str) -> &mut Charged {
        self.charged.entry(scope.to_owned()).or_insert_with(|| {
            let admitted = if scope.starts_with("response:") {
                self.pending.pop_front().map(|turn| turn.admitted)
            } else {
                None
            };
            Charged {
                admitted: admitted.unwrap_or_else(|| self.admitted.clone()),
                tokens: 0,
                quote: None,
            }
        })
    }
}

struct Charged {
    admitted: Arc<RequestContext>,
    tokens: u64,
    /// Keep the actual quote so closing the session never reprices a finished response.
    quote: Option<Counts>,
}

impl Charged {
    fn tokens(report: &CanonicalUsage) -> Option<u64> {
        let Charge::Reported(tokens) = Charge::of(Some(ck_quota::Usage {
            total: report.total_tokens,
            input: report.input_tokens,
            output: report.output_tokens,
        })) else {
            return None;
        };
        Some(tokens)
    }

    fn increase(&mut self, report: &CanonicalUsage, price: bool, quote: impl FnOnce() -> Counts) -> Option<(u64, u64)> {
        let increase = Self::tokens(report)?.saturating_sub(self.tokens);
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
            initially_limited: admitted.limited(),
            detection: vad::Detection::default(),
            state: Mutex::new(State {
                admitted,
                pending: VecDeque::new(),
                charged: HashMap::new(),
            }),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn watch(&self, primary: bool) -> Watch {
        self.issuer.clone().watch(
            self.rt.clone(),
            self.initially_limited,
            primary.then(|| self.detection.clone()),
        )
    }

    pub fn configure(&self, body: &mut Vec<u8>) {
        self.detection.configure(body, self.initially_limited);
    }

    pub fn guard(&self, frame: Frame) -> Frame {
        self.detection.guard(frame, || self.issuer.limited(&self.rt.config()))
    }

    /// Admits one more response of the session as a new request of its key.
    pub fn admit(&self, event_id: Option<&str>) -> Result<(), Refusal> {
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
        if admitted.cost_limited() && !self.priced(&self.model) {
            admitted.withdraw();
            return Err(refusal("model_not_allowed", NO_PRICE));
        }
        let mut state = self.lock();
        let admitted = Arc::new(admitted.into_session_turn(&state.admitted));
        state.admitted = admitted.clone();
        state.pending.push_back(Pending {
            event_id: event_id.map(str::to_owned),
            admitted,
        });
        Ok(())
    }

    /// A named error for another event must not discard a pending turn. Without an ID
    /// the refusal belongs to the newest create still waiting for a response.
    pub fn refused(&self, event_id: Option<&str>) {
        let mut state = self.lock();
        if let Some(at) = state
            .pending
            .iter()
            .rposition(|turn| event_id.is_none() || turn.event_id.as_deref() == event_id)
        {
            state.pending.remove(at);
        }
    }

    pub fn response(&self, id: &str) {
        self.lock().scope(&format!("response:{id}"));
    }

    /// Charges a response or transcription that the session just reported. A report
    /// without an id replaces the one before it, so [`Self::settle`] charges the last.
    pub fn charge(&self, scope: Option<&str>, report: &CanonicalUsage) {
        let Some(scope) = scope else {
            return;
        };
        let mut state = self.lock();
        self.apply(state.scope(scope), scope, report);
    }

    /// Both transports, and the final stream read, may see the same cumulative report.
    fn apply(&self, charged: &mut Charged, scope: &str, report: &CanonicalUsage) {
        let price = charged.admitted.cost_limited();
        if let Some((tokens, cost)) = charged.increase(report, price, || self.quote(Some(scope), report))
            && (tokens > 0 || cost > 0)
        {
            let attempt = self.rt.control.attempt(&charged.admitted, 1, ());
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
        let mut counts = Counts::default();
        let mut reported = false;
        for (scope, report) in usage.scoped() {
            reported = true;
            let charged = state.scope(scope);
            self.apply(charged, scope, report);
            counts.add(&charged.quote.unwrap_or_else(|| self.quote(Some(scope), report)));
        }
        let mut cost = 0;
        let debit = usage.attempt().and_then(|report| {
            reported = true;
            let quote = self.quote(None, report);
            counts.add(&quote);
            cost = quote.cost_nano_usd;
            Charged::tokens(report)
        });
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
