//! What a live session's responses are admitted under and charged to.
//!
//! Each `response.create` is a new request of the client key: past the key's token limit or its
//! requests per minute it is refused, while a response under way finishes. It takes no place of
//! the requests at once, because the session has one. A finished response is charged when its
//! usage arrives, so the next admission counts it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ck_data_control::{DataKind, DataRef, Outcome, Purpose, Refused, RequestContext};
use ck_provider::codec::live::Refusal;
use ck_provider::usage_snapshot::{CanonicalUsage, Usage};
use ck_quota::Charge;
use futures_util::future::BoxFuture;

use super::super::client_key::Issuer;
use crate::Runtime;
use crate::net::access;

pub(in super::super) struct Meter {
    rt: Arc<Runtime>,
    issuer: Issuer,
    /// False for a call's sideband: it shows what the call's own session charges.
    charges: bool,
    state: Mutex<State>,
}

struct State {
    /// The admission that usage is charged to: the session's own, then that of the last
    /// `response.create`.
    admitted: Arc<RequestContext>,
    /// The tokens charged so far by usage scope; the session's own scope is the empty one.
    charged: HashMap<String, u64>,
}

impl State {
    /// The tokens `report` adds to what its scope was charged, now counted as charged; `None`
    /// when it reports none. A repeated report adds nothing.
    fn increase(&mut self, scope: &str, report: &CanonicalUsage) -> Option<u64> {
        let Charge::Reported(tokens) = Charge::of(Some(ck_quota::Usage {
            total: report.total_tokens,
            input: report.input_tokens,
            output: report.output_tokens,
        })) else {
            return None;
        };
        let charged = self.charged.entry(scope.to_owned()).or_default();
        let increase = tokens.saturating_sub(*charged);
        *charged += increase;
        Some(increase)
    }
}

impl Meter {
    pub fn new(rt: &Arc<Runtime>, issuer: Issuer, admitted: Arc<RequestContext>, charges: bool) -> Arc<Self> {
        Arc::new(Self {
            rt: rt.clone(),
            issuer,
            charges,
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
            Refused::Quota { reason, .. } => match reason {
                ck_quota::Refusal::Exhausted => {
                    refusal("insufficient_quota", "The API key has reached its token limit.")
                }
                ck_quota::Refusal::StorageUnavailable => refusal(
                    "quota_storage_unavailable",
                    "Quota storage is unavailable; requests on keys with a token limit resume once it is saved again.",
                ),
            },
        })?;
        self.lock().admitted = Arc::new(admitted);
        Ok(())
    }

    /// Charges a response or transcription that the session `stream` just reported. A report
    /// without an id replaces the one before it, so [`Self::settle`] charges the last.
    pub fn charge(&self, stream: u64, scope: Option<&str>, report: &CanonicalUsage) {
        let Some(scope) = scope.filter(|_| self.charges) else {
            return;
        };
        let mut state = self.lock();
        let Some(tokens) = state.increase(scope, report).filter(|&tokens| tokens > 0) else {
            return;
        };
        let admitted = state.admitted.clone();
        drop(state);
        let attempt = self.rt.control.attempt(&admitted, 1, (), output(stream));
        self.rt.control.complete(attempt.completion, total(tokens));
    }

    /// Settles the ended session: charges what `usage` holds and was not charged before.
    pub fn settle(&self, session: &RequestContext, stream: u64, usage: &Usage) -> Outcome {
        let mut state = self.lock();
        let own = usage.attempt().map(|report| ("", report));
        let tokens = own
            .into_iter()
            .chain(usage.scoped())
            .filter_map(|(scope, report)| state.increase(scope, report))
            .reduce(u64::saturating_add);
        let admitted = state.admitted.clone();
        drop(state);
        let attempt = self.rt.control.attempt_under(session, &admitted, 1, (), output(stream));
        self.rt.control.complete(attempt.completion, tokens.and_then(total))
    }
}

fn total(tokens: u64) -> Option<ck_quota::Usage> {
    Some(ck_quota::Usage {
        total: Some(tokens),
        ..Default::default()
    })
}

/// The session's metadata stream, as control refers to it.
fn output(stream: u64) -> DataRef {
    DataRef {
        kind: DataKind::LiveSessionMetadata,
        purpose: Purpose::AttemptOutput,
        source: stream,
        after: 0,
        generation: stream,
    }
}
