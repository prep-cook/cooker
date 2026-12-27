//! The finalizer owns the outcome; only canonical
//! snapshots reach this reporter. Queue credentials and headers stay on the
//! existing authenticated management export, never the ordinary request log.

mod detail;
pub(super) mod identity;
mod observe;
mod session;
mod substitution;
mod wire;

use std::time::Duration;

use axum::http::{HeaderMap, Method};
use ck_data_control::Outcome;
use ck_provider::codec::Operation;
use ck_provider::credential::Credential;
use ck_provider::exec::{Caller, ExecError};
use ck_provider::format::Format;
use ck_provider::usage_snapshot::{CanonicalUsage, ResponseFacts, Usage};
use ck_provider::{classify, credentials, json, registry::dynamic, thinking};
use ck_quota::Charge;

use crate::log::Line;

use super::api::Clock;
use super::usage::UsageQueue;
use detail::Detail;
use identity::{executor_identity, go_timestamp, source};
use observe::Exchange;
pub(crate) use observe::{Telemetry, observe};
pub(crate) use session::SessionFacts;
use wire::{Client, Record, go_headers, queued};

/// Longest client-written text a record copies. Real values are far shorter, and the
/// queue keeps every record for its retention window.
const MAX_CLIENT_TEXT: usize = 1024;

fn bounded(mut text: String) -> String {
    if text.len() > MAX_CLIENT_TEXT {
        let end = (0..=MAX_CLIENT_TEXT).rev().find(|&i| text.is_char_boundary(i));
        text.truncate(end.unwrap_or(0));
    }
    text
}

pub(crate) struct AttemptReport<'a> {
    pub line: &'a Line,
    pub caller: &'a Caller,
    pub credential: &'a Credential,
    pub upstream_model: &'a str,
    pub endpoint: &'a str,
    pub method: &'a Method,
    pub operation: Option<Operation>,
    pub stream: bool,
    pub session: SessionFacts,
    pub headers: &'a HeaderMap,
    pub latency: Duration,
    pub response_headers: Option<Vec<(String, Vec<String>)>>,
    pub error: Option<&'a ExecError>,
    /// The client's arrival: its addresses and the origin of the timings.
    pub clock: &'a Clock,
    /// The client's body and the format it arrived in, before any rewrite.
    pub request_body: &'a [u8],
    pub format: Format,
    pub observed: Option<&'a Telemetry>,
}

/// Capture the headers of a successful start only when the existing sink is enabled.
pub(crate) fn response_headers(queue: &UsageQueue, headers: &HeaderMap) -> Option<Vec<(String, Vec<String>)>> {
    queue.accepts().then(|| go_headers(headers))
}

pub(crate) fn publish(
    queue: &UsageQueue,
    report: AttemptReport<'_>,
    usage: &Usage,
    facts: &ResponseFacts,
    outcome: &Outcome,
    debit_scope: Option<&str>,
) {
    // Go records no usage for Alpha Search (`Server.codexAlphaSearch`).
    if !queue.accepts() || report.operation == Some(Operation::AlphaSearch) {
        return;
    }
    let total = match outcome.charge {
        Charge::Reported(n) => Some(n),
        Charge::Unreported => None,
    };
    let none = CanonicalUsage::default();
    let owned = usage.attempt().unwrap_or(&none);
    // The charge also includes named scopes, which have rows of their own: this row shows only
    // its own total, and none when nothing or another scope was charged.
    let owned_total = total.filter(|_| debit_scope.is_none()).and_then(|_| charged(owned));
    let detail = Detail::canonical(owned, facts, owned_total);
    let (observed, auth_id) = (report.observed, report.credential.id.as_str());
    let (mut record, client) = report.record(detail, facts);
    // A Claude stream that owed usage and ended without it, kept for its cache telemetry.
    let owed = || observed.is_some_and(|o| o.lock().usage_required);
    if usage.attempt().is_none() && !record.failed && record.claude_cache.is_some() && owed() {
        record.usage_observed = Some(false);
        record.detail = Detail::default();
    }
    queue.enqueue(queued(&record, &client));
    record.claude_cache = None;
    for (scope, observed) in usage.scoped() {
        let scope_total = if debit_scope == Some(scope) {
            total
        } else if scope.starts_with("tool:") {
            charged(observed)
        } else {
            observed.total_tokens
        };
        record.detail = Detail::canonical(observed, facts, scope_total);
        record.usage_scope = scope.to_owned();
        queue.enqueue(queued(&record, &client));
    }
    let upstream_model = observed.map_or_else(String::new, |o| o.lock().upstream_model.clone());
    substitution::warn_model_substitution(&record, &upstream_model, auth_id);
}

/// The tokens a report counts for, as a debit counts them.
fn charged(report: &CanonicalUsage) -> Option<u64> {
    match Charge::of(Some(ck_quota::Usage {
        total: report.total_tokens,
        input: report.input_tokens,
        output: report.output_tokens,
    })) {
        Charge::Reported(tokens) => Some(tokens),
        Charge::Unreported => None,
    }
}

impl AttemptReport<'_> {
    fn record(self, detail: Detail, facts: &ResponseFacts) -> (Record, Client) {
        let client = self.client();
        let (provider, executor_type) = executor_identity(self.credential);
        let begin = chrono::Local::now() - chrono::TimeDelta::from_std(self.latency).unwrap_or_default();
        let fail_status = self.error.map_or(200, classify::go_status);
        let response_headers = self
            .response_headers
            .unwrap_or_else(|| self.error.map(|e| go_headers(&e.headers)).unwrap_or_default());
        let body = String::from_utf8_lossy(self.request_body);
        let tier = json::get(body.as_bytes(), "service_tier").str().trim().to_owned();
        let effort = thinking::extract_reasoning_effort(self.request_body, self.format.as_str(), &self.line.route);
        let mut record = Record {
            timestamp: go_timestamp(&begin),
            latency_ms: i64::try_from(self.latency.as_millis()).unwrap_or(i64::MAX),
            // Named scopes of this attempt must keep the same execution ID.
            execution_id: uuid::Uuid::new_v4().to_string(),
            provider,
            executor_type: executor_type.to_owned(),
            model: thinking::parse_suffix(self.upstream_model).model_name,
            public_route: bounded(self.line.route.clone()),
            source: source(self.credential, &client.api_key),
            auth_index: credentials::auth_index(self.credential),
            access_token_sha256: credentials::access_token_sha256(self.credential),
            auth_type: dynamic::auth_kind(self.credential).unwrap_or_default().to_owned(),
            reasoning_effort: effort,
            service_tier: if tier.is_empty() {
                "auto".to_owned()
            } else {
                bounded(tier)
            },
            prompt_prefix_hash: observe::prompt_prefix(self.format, self.request_body),
            generate: self.operation != Some(Operation::CountTokens)
                && json::get(body.as_bytes(), "generate").kind != json::Kind::False,
            stream: self.stream,
            failed: self.error.is_some(),
            fail_status: i64::from(fail_status),
            fail_body: self.error.map(classify::error_text).unwrap_or_default(),
            detail,
            // As the sink bounds it.
            response_model: facts.model.clone().filter(|m| m.len() <= 128).unwrap_or_default(),
            response_headers,
            attempt: self.line.attempt,
            target: self.line.target.clone(),
            selection: self.line.selection,
            ..Record::default()
        };
        if let Some(observed) = self.observed {
            let mut seen = observed.lock();
            record.ttft_ms = i64::try_from(seen.ttft().as_millis()).unwrap_or(i64::MAX);
            record.timings = seen.exchange.timings(self.clock);
            record.claude_cache = seen.claude_cache.take().map(|cache| {
                seen.exchange.claude_cache(
                    cache,
                    (observed.started, begin.timestamp_millis()),
                    record.latency_ms,
                    self.line.attempt.saturating_sub(1) as usize,
                    self.session.compaction,
                )
            });
            if let Some(effort) = seen.effort.take() {
                record.reasoning_effort = effort;
            }
            if let Some(model) = seen.response_model.take() {
                record.response_model = model;
            }
        } else {
            // A live session's executor reports no stages; the client's side is timed.
            record.timings = Exchange::default().timings(self.clock);
        }
        record.reasoning_effort = bounded(record.reasoning_effort);
        (record, client)
    }

    /// Who sent the request and from where.
    fn client(&self) -> Client {
        // A client key is named by its id, never by its secret value.
        let api_key = self.line.reference.as_deref().unwrap_or_default();
        let forwarded: Vec<_> = self.headers.get_all("x-forwarded-for").iter().map(text).collect();
        let agent = self.headers.get("user-agent").map(text).unwrap_or_default();
        Client {
            client_ip: self.clock.client_ip().to_owned(),
            resolved_client_ip: self.clock.resolved_client_ip().to_owned(),
            x_forwarded_for: bounded(forwarded.join(", ").trim().to_owned()),
            user_agent: bounded(agent.trim().to_owned()),
            session_id: self.session.id.clone(),
            parent_session_id: self.session.parent.clone(),
            is_fork: self.session.fork,
            node_kind: self.session.node_kind.to_owned(),
            is_compaction: self.session.compaction,
            session_source: self.session.source,
            request_id: self.clock.request_id().to_owned(),
            endpoint: format!("{} {}", self.method, self.endpoint),
            api_key: api_key.to_owned(),
            access_provider: self.caller.provider.clone(),
        }
    }
}

fn text(value: &axum::http::HeaderValue) -> String {
    String::from_utf8_lossy(value.as_bytes()).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_text_is_cut_at_a_character() {
        assert_eq!(bounded("priority".into()), "priority");
        let long = format!("a{}", "\u{e9}".repeat(MAX_CLIENT_TEXT));
        assert_eq!(bounded(long).len(), MAX_CLIENT_TEXT - 1);
    }
}
