//! The settlement of an ended attempt: its native binding, debit, records and lease result.

use std::sync::PoisonError;

use super::*;
use crate::observability::usage_costs::Report;
use crate::observability::usage_record::{AttemptReport, SessionFacts};

/// The token counts of one report.
fn counts(report: &usage_snapshot::CanonicalUsage) -> Usage {
    Usage {
        total: report.total_tokens,
        input: report.input_tokens,
        output: report.output_tokens,
    }
}

/// Two reports as one: each one's own total, or its input and output without one, is added.
fn add(a: Usage, b: Usage) -> Usage {
    let sum = |a: Option<u64>, b: Option<u64>| a.into_iter().chain(b).reduce(u64::saturating_add);
    let total = |usage: Usage| usage.total.or_else(|| sum(usage.input, usage.output));
    Usage {
        total: sum(total(a), total(b)),
        input: sum(a.input, b.input),
        output: sum(a.output, b.output),
    }
}

impl Progress<'_> {
    /// Puts the counts the upstream itself last reported, where the executor noted them, in place
    /// of those a cut attempt published: a translator may hold counts back until its answer ends,
    /// which a cut answer never does. What was published besides counts stays.
    pub(super) fn take_reported(&self, usage: &mut usage_snapshot::Usage) {
        if self.cut
            && let Some(reported) = self.usage.reported()
        {
            let published = usage.attempt().cloned().unwrap_or_default();
            let counted = usage_snapshot::CanonicalUsage {
                service_tier: published.service_tier,
                dimensions: published.dimensions,
                final_snapshot: published.final_snapshot,
                ..reported
            };
            usage.replace(None, counted);
        }
    }
}

impl Finalizer {
    /// The native binding a finished attempt may publish. An attempt whose reference the upstream
    /// did not confirm fails here. The claim on confirming storage ends with this step.
    pub(super) fn native_binding(
        &self,
        result: &mut Result<(), ExecError>,
        seen: &mut Progress<'_>,
    ) -> Option<ck_data_control::continuation::NativeBinding> {
        let mut confirmation = seen
            .confirmation
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let native = self.native.as_ref()?;
        let mut observation = native.observation.lock().unwrap_or_else(PoisonError::into_inner);
        match &mut *observation {
            NativeObservation::Confirmed => {
                if let Some(lease) = confirmation.take() {
                    lease.confirmed();
                }
                None
            }
            NativeObservation::Repair { missing_echo, rejected } => {
                if *missing_echo && let Some(lease) = confirmation.take() {
                    lease.ignored();
                }
                if let (Some(id), Some(observed)) = (self.previous, rejected) {
                    self.rt.responses.invalidate_native(&self.call.scope, id, observed);
                }
                if result.is_ok() {
                    *result = Err(ExecError::local(
                        502,
                        FailureScope::Request,
                        "upstream did not confirm native continuation",
                    ));
                }
                None
            }
            NativeObservation::Stored(_) if result.is_ok() => {
                let NativeObservation::Stored(binding) = std::mem::take(&mut *observation) else {
                    unreachable!()
                };
                Some(binding)
            }
            _ => None,
        }
    }

    /// The reports that count, each once: the attempt's own and those of the tools it ran, or
    /// that of a job.
    fn reports<'u>(&self, usage: &'u usage_snapshot::Usage) -> Vec<Report<'u>> {
        let scoped = |kind: &'static str| {
            (usage.scoped())
                .filter(move |(scope, _)| scope.starts_with(kind))
                .map(|(scope, report)| (Some(scope), report))
        };
        match self.call.protocol {
            // These codecs publish the one claimed job report under its own scope.
            Protocol::Video(_) | Protocol::ImagePoll => scoped("job:").take(1).collect(),
            protocol if protocol.operation() == Operation::CountTokens => Vec::new(),
            _ => {
                let own = usage.attempt().map(|report| (None, report));
                own.into_iter().chain(scoped("tool:")).collect()
            }
        }
    }

    /// Counts what the attempt used and what that costs at the prices of the model it `sent`, or
    /// of the target's without one. The usage to debit, once, and the scope it was reported under
    /// when that is a job's.
    pub(super) fn account<'u>(
        &self,
        target: &Target,
        sent: Option<&str>,
        usage: &'u usage_snapshot::Usage,
    ) -> (Option<&'u str>, Option<Usage>, u64) {
        let reports = self.reports(usage);
        let key = self.line.reference.as_deref();
        let credential = &target.candidate.credential;
        let model = sent.unwrap_or(&target.upstream_model);
        let cost_nano_usd =
            (self.rt.costs).attempt(&self.rt.config(), credential, model, key, &self.line.route, &reports);
        let job = (reports.iter()).find_map(|(scope, _)| scope.filter(|scope| scope.starts_with("job:")));
        let debit = reports.iter().map(|(_, report)| counts(report)).reduce(add);
        (job, debit, cost_nano_usd)
    }

    pub(super) fn usage_report<'r>(
        &'r self,
        target: &'r Target,
        result: &'r Result<(), ExecError>,
        session: SessionFacts,
        seen: &'r mut Progress<'_>,
    ) -> AttemptReport<'r> {
        let call = &self.call;
        AttemptReport {
            line: &self.line,
            caller: &call.access,
            credential: &target.candidate.credential,
            upstream_model: &target.upstream_model,
            endpoint: call.path(),
            method: &call.method,
            operation: Some(call.protocol.operation()),
            stream: call.stream,
            session,
            headers: &call.headers,
            latency: seen.started_at.elapsed(),
            response_headers: seen.reported_headers.take(),
            error: result.as_ref().err(),
            clock: &call.origin,
            request_body: &call.body,
            format: call.protocol.format(),
            observed: seen.telemetry.as_deref(),
        }
    }

    /// The settled attempt in the observation, the log and the failed-request file.
    pub(super) fn record(
        &self,
        target: &Target,
        result: &Result<(), ExecError>,
        debit: Option<Usage>,
        settled: &Outcome,
        seen: &Progress<'_>,
    ) {
        let observation = self.call.observation.as_ref().or(seen.native_exchange.as_ref());
        if let (Some(obs), Some(ordinal)) = (observation, seen.logical) {
            obs.settled(ordinal, result.is_ok(), seen.failure, debit, settled);
        }
        let error = result.as_ref().err();
        let status = error.map_or(200, |error| error.status);
        log::settled(&self.line, status, settled);
        attempt_log::note(&self.call.origin, target, seen.answered, status, error);
    }

    /// Whether the attempt was cut off, so its outcome says nothing of the credential.
    pub(super) fn unfinished(&self, streams: &Streams, result: &Result<(), ExecError>) -> bool {
        // Before the upstream answered only `result` tells: the dropped start ends the stream
        // as `ProducerLost`.
        let stopped = streams.response.cancelled().now_or_never();
        stopped == Some(Terminal::Shutdown)
            || result.as_ref().is_err_and(owner_stopped)
            || self.call.socket.is_some() && stopped == Some(Terminal::Cancelled)
    }
}
