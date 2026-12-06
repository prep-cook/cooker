//! Source: prep-cook/cooker 546ca49d crates/ck-server/src/observability/usage_record.rs
//! (Tracker::start/usage/publish). The finalizer owns the outcome; only canonical
//! snapshots reach this reporter. Queue credentials and headers stay on the
//! existing authenticated management export, never the ordinary request log.

mod detail;
mod identity;
mod wire;

use std::time::Duration;

use axum::http::{HeaderMap, Method};
use ck_data_control::Outcome;
use ck_provider::codec::Operation;
use ck_provider::credential::Credential;
use ck_provider::exec::{Caller, ExecError};
use ck_provider::usage_snapshot::{CanonicalUsage, ResponseFacts, Usage};
use ck_provider::{classify, credentials, registry::dynamic, thinking};
use ck_quota::Charge;

use crate::log::Line;

use super::usage::UsageQueue;
use detail::Detail;
use identity::{executor_identity, go_timestamp, source};
use wire::{Client, Record, go_headers, queued};

pub(crate) struct AttemptReport<'a> {
    pub line: &'a Line,
    pub caller: &'a Caller,
    pub credential: &'a Credential,
    pub upstream_model: &'a str,
    pub endpoint: &'a str,
    pub method: &'a Method,
    pub operation: Option<Operation>,
    pub stream: bool,
    pub session: Option<&'a str>,
    pub headers: &'a HeaderMap,
    pub latency: Duration,
    pub response_headers: Option<Vec<(String, Vec<String>)>>,
    pub error: Option<&'a ExecError>,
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
    if !queue.accepts() {
        return;
    }
    let total = match outcome.charge {
        Charge::Reported(n) => Some(n),
        Charge::Unreported => None,
    };
    let none = CanonicalUsage::default();
    let owned = usage.attempt().unwrap_or(&none);
    let owned_total = if report.operation.is_none() {
        // The charge for a live session also includes named scopes; export only
        // this record's own resolved total, never the aggregate on this row.
        match Charge::of(Some(ck_quota::Usage {
            total: owned.total_tokens,
            input: owned.input_tokens,
            output: owned.output_tokens,
        })) {
            Charge::Reported(tokens) => Some(tokens),
            Charge::Unreported => None,
        }
    } else {
        total.filter(|_| debit_scope.is_none())
    };
    let detail = Detail::canonical(owned, facts, owned_total);
    let (mut record, client) = report.record(detail, facts, outcome);
    queue.enqueue(queued(&record, &client));
    for (scope, observed) in usage.scoped() {
        let scope_total = if debit_scope == Some(scope) {
            total
        } else {
            observed.total_tokens
        };
        record.detail = Detail::canonical(observed, facts, scope_total);
        record.usage_scope = scope.to_owned();
        queue.enqueue(queued(&record, &client));
    }
}

impl AttemptReport<'_> {
    fn record(self, detail: Detail, facts: &ResponseFacts, outcome: &Outcome) -> (Record, Client) {
        let (provider, executor_type) = executor_identity(self.credential);
        let begin = chrono::Local::now() - chrono::TimeDelta::from_std(self.latency).unwrap_or_default();
        let fail_status = self.error.map_or(200, classify::go_status);
        let response_headers = self
            .response_headers
            .unwrap_or_else(|| self.error.map(|e| go_headers(&e.headers)).unwrap_or_default());
        // Existing legacy keys retain the privileged usage-export contract. New
        // control keys are represented by their stable ref, not their secret.
        let api_key = self.line.reference.as_deref().unwrap_or(&self.caller.principal);
        let client = Client {
            x_forwarded_for: header(self.headers, "x-forwarded-for"),
            user_agent: header(self.headers, "user-agent"),
            session_id: self.session.unwrap_or_default().to_owned(),
            request_id: self.line.request.to_string(),
            endpoint: format!("{} {}", self.method, self.endpoint),
            api_key: api_key.to_owned(),
            access_provider: self.caller.provider.clone(),
            ..Client::default()
        };
        let record = Record {
            timestamp: go_timestamp(&begin),
            latency_ms: i64::try_from(self.latency.as_millis()).unwrap_or(i64::MAX),
            // Named scopes of this attempt must keep the same execution ID.
            execution_id: uuid::Uuid::new_v4().to_string(),
            provider,
            executor_type: executor_type.to_owned(),
            model: thinking::parse_suffix(self.upstream_model).model_name,
            alias: self.line.route.clone(),
            source: source(self.credential, api_key),
            auth_index: credentials::auth_index(self.credential),
            access_token_sha256: credentials::access_token_sha256(self.credential),
            auth_type: dynamic::auth_kind(self.credential).unwrap_or_default().to_owned(),
            service_tier: "auto".to_owned(),
            generate: self.operation != Some(Operation::CountTokens),
            stream: self.stream,
            failed: self.error.is_some(),
            fail_status: i64::from(fail_status),
            fail_body: self.error.map(classify::error_text).unwrap_or_default(),
            detail,
            response_model: facts.model.clone().unwrap_or_default(),
            response_headers,
            attempt: self.line.attempt,
            target: self.line.target.clone(),
            selection: self.line.selection,
            control_ref: outcome.record.clone(),
            ..Record::default()
        };
        (record, client)
    }
}

fn header(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
        .unwrap_or_default()
}
