//! The service-owned finalizer of one attempt: dispatch, producer end, settlement and release.

use super::*;
use crate::observability::usage_record;

mod answer;
mod send;
mod settle;

pub(super) use send::Wire;

/// Why an upstream did not answer an attempt, with what it proves of the upstream's rejection.
pub(super) type StartRefusal = (ExecError, Option<Rejection>);
type StartedAttempt = Result<(Arc<Streams>, HeaderMap, u16, Option<Exchange>), StartRefusal>;

pub(super) enum Start {
    Storage(StreamFailure),
    Unavailable,
    Ended(Terminal),
    Sent(Box<StartedAttempt>, Option<ck_data_control::lcp::Match>),
}

/// The service-owned finalizer of one attempt: what stays the same until its end.
pub(super) struct Finalizer {
    pub(super) native_pick: Option<(u64, Option<usize>)>,
    pub(super) selected: Option<(u64, u32, u32, Option<u32>)>,
    pub(super) native: Option<NativeAttempt>,
    pub(super) gemini_wire: GeminiWire,
    pub(super) previous: Option<ck_data_control::continuation::ResponseId>,
    pub(super) cancel: Option<CancellationToken>,
    /// Whether the attempt is read on for its usage after its client left (`Run::drains`).
    pub(super) drains: bool,
    pub(super) private: bool,
    pub(super) http_only: bool,
    pub(super) identity: Identity,
    /// The request's context for the executor.
    pub(super) call: Arc<Call>,
    pub(super) config: Arc<Config>,
    pub(super) rules: Arc<Rules>,
    pub(super) routed: Arc<Routed>,
    pub(super) bind_dispatch: bool,
    pub(super) derived_session: Option<String>,
    pub(super) line: log::Line,
    /// After `call`, whose last share closes a socket's execution session through it.
    pub(super) rt: Arc<Runtime>,
}

pub(super) struct Settled {
    pub(super) result: Result<(), ExecError>,
    pub(super) job_submitted: bool,
}

impl Settled {
    fn new(result: Result<(), ExecError>, usage: &ck_provider::exec::UsageSink) -> Self {
        Self {
            result,
            job_submitted: usage.job_submitted(),
        }
    }
}

/// What the attempt holds until one step of its finalizer uses it or lets it go.
pub(super) struct Parts {
    pub(super) streams: Arc<Streams>,
    pub(super) publication: Option<Arc<Publication>>,
    pub(super) wire: Wire,
    pub(super) usage_reader: Reader,
    pub(super) attempt: ck_data_control::Attempt<Target>,
    /// The attempt's start: its streams and the upstream's response headers, or the refusal.
    pub(super) started: oneshot::Sender<Start>,
    pub(super) outcome: oneshot::Sender<Settled>,
    /// The settlement gate: opened once the attempt is settled in memory. Dropped unopened
    /// (an unwinding finalizer), it releases its waiters too.
    pub(super) settled: watch::Sender<bool>,
    /// The lease of an attempt that committed; dropped unsent otherwise.
    pub(super) lease: oneshot::Receiver<Lease>,
}

/// What the finalizer learned of its attempt so far.
struct Progress<'a> {
    picked: Picked,
    started_at: Instant,
    usage: ck_provider::exec::UsageSink,
    telemetry: Option<Arc<usage_record::Telemetry>>,
    /// The claim on confirming native storage, until the native observation is read.
    confirmation: std::sync::Mutex<Option<ck_data_control::continuation::Confirmation<'a>>>,
    /// The attempt's ordinal in the observation.
    logical: Option<std::num::NonZeroU32>,
    /// When the wait for the usage of a departed client's attempt ends.
    drain_until: Option<tokio::time::Instant>,
    /// The attempt was cut once that wait ran out, or at once where there is none: its answer never
    /// ended, so it is not kept, even where a socket's turn has no error.
    cut: bool,
    /// The status of the response a producer read.
    answered: Option<u16>,
    reported_headers: Option<Vec<(String, Vec<String>)>>,
    native_exchange: Option<Exchange>,
    failure: Option<AttemptFailure>,
}

impl Progress<'_> {
    /// No attempt to settle when storage refused the request before dispatch.
    fn unsent_storage(&self, error: &ExecError) -> Option<StreamFailure> {
        if self.usage.sent() {
            return None;
        }
        errors::Refusal::storage(error)?;
        error.stream_failure
    }

    fn new(picked: Picked, queue: &crate::observability::usage::UsageQueue) -> Self {
        let started_at = Instant::now();
        let (usage, telemetry) = usage_record::observe(queue, started_at);
        Self {
            picked,
            started_at,
            usage,
            telemetry,
            confirmation: std::sync::Mutex::new(None),
            logical: None,
            drain_until: None,
            cut: false,
            answered: None,
            reported_headers: None,
            native_exchange: None,
            failure: None,
        }
    }
}

/// Holds the attempt while a test keeps `gate` set.
#[cfg(test)]
async fn hold(gate: &std::sync::Mutex<Option<crate::testing::DispatchGate>>) {
    let gate = gate.lock().unwrap().take();
    if let Some(gate) = gate {
        let _ = gate.ready.send(());
        let _ = gate.release.await;
    }
}

fn admit_native(
    rt: &Runtime,
    config: &Arc<Config>,
    snapshot: crate::observability::capture::dispatcher::Snapshot,
    proof: ck_provider::codec::AcceptedNativeStream,
    epoch: u64,
    credential: &Arc<ck_provider::credential::Credential>,
    row: Option<usize>,
) -> Option<(Exchange, std::num::NonZeroU32)> {
    use crate::observability::capture::projection::{OutboundModel, SelectedModel};
    let generation = rt.observed_config_generation(config)?;
    let target = rt.store.observed_slot(epoch, credential)?;
    let model = row
        .and_then(|r| u32::try_from(r.checked_add(1)?).ok())
        .map_or(SelectedModel::Unavailable, |ordinal| SelectedModel::Catalogue {
            ordinal,
        });
    let obs = rt.observation.get()?.admit_native(snapshot, proof)?;
    let n = obs.gateway_attempt(generation, epoch, target, None, model, OutboundModel::Unavailable)?;
    Some((obs, n))
}

impl Finalizer {
    /// Names drop last to first: an unsent attempt lets `wire` go before `usage_reader`, and
    /// `this`, whose last share of `call` closes a socket's upstream session, before `attempt`
    /// frees its request ID.
    pub(super) async fn run(self, parts: Parts) {
        let Parts {
            streams,
            publication,
            mut usage_reader,
            mut wire,
            mut attempt,
            started,
            outcome,
            settled: gate,
            lease,
        } = parts;
        let this = self;
        let (started, outcome, gate, lease) = (started, outcome, gate, lease);
        #[cfg(test)]
        hold(&this.rt.before_dispatch).await;
        let target = &attempt.target;
        if let Some((terminal, start)) = this.withheld(target) {
            wire.response.finish(terminal);
            let _ = started.send(start);
            return;
        }
        let counting = this.call.protocol.operation() == Operation::CountTokens;
        let mut picked = target.picked.clone();
        if this.bind_dispatch && !counting {
            this.bind(&mut picked);
        }
        // Built before the attempt's clock starts.
        let client_session = this.client_session(&picked);
        let usage_handle = wire.response.allocator();
        let mut seen = Progress::new(picked, this.rt.usage_queue());
        let answer = this
            .send(target, wire, client_session.as_deref(), &streams, &mut seen)
            .await;
        if let Some(cause) = answer.as_ref().err().and_then(|error| seen.unsent_storage(error)) {
            // Everything is free before the client hears of it: it may send its next request at once.
            drop((usage_reader, usage_handle, publication, streams, seen));
            drop(this);
            drop(attempt);
            let _ = started.send(Start::Storage(cause));
            return;
        }
        // Count adapters may refuse a locally unsupported endpoint after refencing.
        if this.bind_dispatch && counting && !answer.as_ref().is_err_and(ck_provider::pipeline::refused_local_count) {
            this.bind(&mut seen.picked);
        }
        // Read here: the start below takes the pick.
        let session = this.call.session.get().cloned().unwrap_or_default();
        let session = session.picked(seen.picked.lcp.as_ref());
        let mut result = this.answered(target, answer, &streams, started, &mut seen).await;
        #[cfg(test)]
        hold(&this.rt.before_settlement).await;
        let binding = this.native_binding(&mut result, &mut seen);
        // Every outcome above left the response stream with a terminal, so the reader ends.
        let (mut usage, facts) = usage_snapshot::read(usage_handle, &mut usage_reader).await;
        seen.take_reported(&mut usage);
        let (debit_scope, debit, cost) = this.account(target, seen.usage.noted_model().as_deref(), &usage);
        let settled: Outcome = this.rt.control.complete(attempt.completion, debit, cost);
        let report = this.usage_report(target, &result, session, &mut seen);
        usage_record::publish(this.rt.usage_queue(), report, &usage, &facts, &settled, debit_scope);
        this.record(target, &result, debit, &settled, &seen);
        if let Some(publication) = publication {
            publication.ended(result.is_ok() && !seen.cut, binding);
        }
        // The debit is in memory: the client may finish, and a failed attempt may answer. A client
        // may send its next request at once, so the place of this one is free by then.
        attempt.request.leave();
        gate.send_replace(true);
        let _ = outcome.send(Settled::new(result.clone(), &seen.usage));
        let unfinished = this.unfinished(&streams, &result);
        drop(settled);
        drop(attempt.request);
        // Even without a client, the usage reader protects the exchange through settlement.
        drop((usage_reader, streams));
        // A committed attempt's selection result is the producer's outcome. One cut off because
        // its client left, or by a shutdown, has none: its lease is dropped.
        if let Some(lease) = lease.await.ok().filter(|_| !unfinished) {
            lease.complete(this.selected(target, &result));
        }
    }

    /// What the scheduler learns of the attempt.
    fn selected(&self, target: &Target, result: &Result<(), ExecError>) -> Selected {
        match result {
            Ok(()) => Selected::Success,
            Err(error) => Selected::Failure(candidate::classify(error, &target.candidate.credential, &self.rules)),
        }
    }

    /// Why the attempt is not sent at all: the terminal of its stream and its start.
    fn withheld(&self, target: &Target) -> Option<(Terminal, Start)> {
        if self.rt.response_shutdown.is_cancelled() {
            return Some((Terminal::Shutdown, Start::Ended(Terminal::Shutdown)));
        }
        if self.cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
            return Some((Terminal::Cancelled, Start::Ended(Terminal::Cancelled)));
        }
        // Recheck at dispatch, including each alias-pool send, not only when the
        // handler selected this lease. No network I/O runs under the store lock.
        (!self.rt.store.can_dispatch(&target.candidate.credential)).then_some((Terminal::Gone, Start::Unavailable))
    }

    /// Whether a shutdown or the attempt's own client ended it.
    fn owner_ended(&self) -> bool {
        self.rt.response_shutdown.is_cancelled() || self.cancel.as_ref().is_some_and(CancellationToken::is_cancelled)
    }

    fn bind(&self, picked: &mut Picked) {
        self.rt
            .control
            .selector()
            .bind_dispatch(self.routed.selection(&[]), picked, Instant::now());
    }
}
