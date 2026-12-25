//! Usage records compared with Go.

use super::*;

/// A `UsageSink` call other than a reported payload (Server 13's additions).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum UsageEvent {
    RequestFor(String, Vec<u8>),
    UpstreamModel(String),
    ResponseModel(String),
    RoundTripStarted,
    FirstByte,
    Token(bool),
    Publish,
    PublishFailure(u16, String),
    /// `publish_failure_with_usage`: the failure keeps the usage reported so far.
    PublishFailureWithUsage(u16, String),
    UsageRequired,
    Discard,
}

/// Records what an executor reports to its usage sink: the payloads (Server 6) and,
/// in order, every other call.
#[derive(Default)]
pub(crate) struct UsageLog(Mutex<Vec<(&'static str, Format, Vec<u8>)>>, Mutex<Vec<UsageEvent>>);

impl crate::exec::UsageObserver for UsageLog {
    fn response_body(&self, format: Format, body: &[u8]) {
        self.0.lock().unwrap().push(("body", format, body.to_vec()));
    }
    fn response_line(&self, format: Format, line: &[u8]) {
        self.0.lock().unwrap().push(("line", format, line.to_vec()));
    }
    fn request(&self, format: Format, payload: &[u8]) {
        self.0.lock().unwrap().push(("request", format, payload.to_vec()));
    }
    fn request_for(&self, identifier: &str, payload: &[u8]) {
        self.event(UsageEvent::RequestFor(identifier.into(), payload.to_vec()));
    }
    fn upstream_model(&self, model: &str) {
        self.event(UsageEvent::UpstreamModel(model.into()));
    }
    fn response_model(&self, model: &str) {
        self.event(UsageEvent::ResponseModel(model.into()));
    }
    fn round_trip_started(&self) {
        self.event(UsageEvent::RoundTripStarted);
    }
    fn first_byte(&self) {
        self.event(UsageEvent::FirstByte);
    }
    fn token_event(&self, is_token: bool) {
        self.event(UsageEvent::Token(is_token));
    }
    fn publish(&self) {
        self.event(UsageEvent::Publish);
    }
    fn publish_failure(&self, status: u16, body: &str) {
        self.event(UsageEvent::PublishFailure(status, body.into()));
    }
    fn publish_failure_with_usage(&self, status: u16, body: &str) {
        self.event(UsageEvent::PublishFailureWithUsage(status, body.into()));
    }
    fn usage_required(&self) {
        self.event(UsageEvent::UsageRequired);
    }
    fn discard(&self) {
        self.event(UsageEvent::Discard);
    }
}

impl UsageLog {
    pub(crate) fn sink(self: &Arc<Self>) -> crate::exec::UsageSink {
        crate::exec::UsageSink::new(self.clone())
    }

    fn event(&self, event: UsageEvent) {
        self.1.lock().unwrap().push(event);
    }

    pub(crate) fn events(&self) -> Vec<UsageEvent> {
        self.1.lock().unwrap().clone()
    }

    /// Whether a TTFT is recorded: the server's `Ttft` (Go `StartResponseTTFT`,
    /// `MarkFirstResponseByte`, `ObserveTokenEvent`, `ttftDuration` > 0).
    fn ttft_set(&self) -> bool {
        let (mut started, mut ttft, mut packet) = (false, false, false);
        for event in self.events() {
            match event {
                UsageEvent::RoundTripStarted if !ttft => started = true,
                UsageEvent::FirstByte if started => (ttft, started) = (true, false),
                UsageEvent::Token(is_token) if started => {
                    packet = true;
                    if is_token {
                        (ttft, started) = (true, false);
                    }
                }
                _ => {}
            }
        }
        ttft || packet
    }

    /// The reported upstream payloads (bodies and lines, `data:` stripped), in order.
    fn payloads(&self) -> Vec<(Format, Vec<u8>)> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|(kind, _, _)| *kind != "request")
            .map(|(_, f, p)| {
                let t = p.trim_ascii();
                (*f, t.strip_prefix(b"data:").map_or(t, <[u8]>::trim_ascii).to_vec())
            })
            .collect()
    }
}

/// Token counts in a reported upstream payload, by the payload's format:
/// (input, output, total, cached).
fn reported_tokens(format: Format, payload: &[u8]) -> Option<[i64; 4]> {
    use crate::json as gj;
    let pick = |paths: &[&str]| paths.iter().map(|p| gj::get(payload, p)).find(|r| r.exists());
    let (usage, keys): (_, [&str; 4]) = match format {
        Format::OpenAI => (
            pick(&["usage"]),
            [
                "prompt_tokens",
                "completion_tokens",
                "total_tokens",
                "prompt_tokens_details.cached_tokens",
            ],
        ),
        Format::Codex | Format::OpenAIResponse => (
            pick(&["response.usage", "usage"]),
            [
                "input_tokens",
                "output_tokens",
                "total_tokens",
                "input_tokens_details.cached_tokens",
            ],
        ),
        Format::Interactions => (
            pick(&["interaction.usage", "usage"]),
            [
                "total_input_tokens",
                "total_output_tokens",
                "total_tokens",
                "total_cached_tokens",
            ],
        ),
        _ => (None, ["", "", "", ""]),
    };
    let usage = usage?;
    let mut t = keys.map(|k| usage.get(k).int());
    // Go's usage parsers fill a missing total with input + output.
    if t[2] == 0 {
        t[2] = t[0] + t[1];
    }
    Some(t)
}

/// The response model a reported payload names, by format (Go's extractors need one
/// valid JSON value).
fn reported_model(format: Format, payload: &[u8]) -> Option<String> {
    if !crate::json::valid(payload) {
        return None;
    }
    let paths: &[&str] = match format {
        Format::Codex | Format::OpenAIResponse => &["response.model", "model"],
        Format::Interactions => &["interaction.model", "model"],
        _ => &["model"],
    };
    paths
        .iter()
        .map(|p| crate::json::get(payload, p).str().into_owned())
        .find(|m| !m.is_empty())
}

/// The record the server publishes from these reports (ck_server::observability::usage_record
/// `Tracker::publish`): the executor's first `publish`/`publish_failure`, else nothing
/// after `discard`, else the attempt's `failure`, else a success, which `usage_required` drops when no usage was
/// reported. `(failed, status, body)`; `None` when nothing is published.
fn rust_record(log: &UsageLog, failure: Option<&(u16, String)>) -> Option<(bool, u16, String)> {
    let events = log.events();
    let published = events.iter().find_map(|e| match e {
        UsageEvent::Publish => Some((false, 0, String::new())),
        UsageEvent::PublishFailure(status, body) | UsageEvent::PublishFailureWithUsage(status, body) => {
            Some((true, *status, body.trim().to_owned()))
        }
        _ => None,
    });
    if published.is_some() {
        return published;
    }
    // `UsageSink::discard`: Go returned before it created a reporter.
    if events.contains(&UsageEvent::Discard) {
        return None;
    }
    if let Some((status, body)) = failure {
        return Some((true, *status, body.trim().to_owned()));
    }
    let usage_reported = log.0.lock().unwrap().iter().any(|(kind, format, payload)| {
        *kind == "body" || {
            let t = payload.trim_ascii();
            let p = t.strip_prefix(b"data:").map_or(t, <[u8]>::trim_ascii);
            reported_tokens(*format, p).is_some() || !crate::kimi_http::response_tier(p).is_empty()
        }
    });
    if events.contains(&UsageEvent::UsageRequired) && !usage_reported {
        return None;
    }
    Some((false, 0, String::new()))
}

/// Checks the usage reports against the record Go's `UsageReporter` published for the
/// same fixture (`extra.usage`): whether a record is published at all, its outcome
/// (failure status and body, from `failure` when the executor publishes nothing), the
/// TTFT presence, the reported tokens (none for a failed attempt), service tier and
/// response model, and the translated reasoning effort. `failure` is the attempt's
/// error as [`go_failure`] maps it.
pub(crate) fn assert_usage_like_go(name: &str, fx: &Value, log: &UsageLog, failure: Option<&(u16, String)>) {
    if fx["request"]["count"].as_bool() == Some(true) {
        // Token counting is not a tracked attempt.
        return;
    }
    if fx["extra"].get("usage").is_none() {
        // This generator did not capture usage.
        return;
    }
    let rust = rust_record(log, failure);
    let Some(record) = fx["extra"]["usage"].as_array().and_then(|r| r.first()) else {
        assert_eq!(rust, None, "{name}: Go publishes no usage record");
        return;
    };
    let rust = rust.unwrap_or_else(|| panic!("{name}: Go publishes a usage record"));
    assert_outcome_like_go(name, record, &rust, log);
    let events = log.events();
    assert_upstream_model(name, fx, &events);
    assert_eq!(
        translated_effort(log, &events),
        record["reasoning_effort"].as_str().unwrap(),
        "{name}: translated reasoning effort"
    );
    let payloads = log.payloads();
    assert_tokens_like_go(name, record, &events, &payloads);
    assert_tier_like_go(name, record, &payloads);
    assert_response_model(name, record, &events, &payloads);
}

fn assert_outcome_like_go(name: &str, record: &Value, rust: &(bool, u16, String), log: &UsageLog) {
    if let Some(status) = record["fail_status"].as_u64() {
        let go = (
            record["failed"].as_bool().unwrap(),
            status as u16,
            record["fail_body"].as_str().unwrap().trim().to_owned(),
        );
        assert_eq!(*rust, go, "{name}: record outcome (failed, status, body)");
        assert_eq!(
            log.ttft_set(),
            record["ttft_set"].as_bool().unwrap(),
            "{name}: TTFT recorded"
        );
    }
}

fn assert_upstream_model(name: &str, fx: &Value, events: &[UsageEvent]) {
    // Go's SetUpstreamModel never reaches the record (it feeds the substitution
    // warning); the reported model must be the one Go sent upstream. Kimi and Devin set
    // it on every upstream request, Meta never.
    let upstream_model = events.iter().rev().find_map(|e| match e {
        UsageEvent::UpstreamModel(m) => Some(m.clone()),
        _ => None,
    });
    if let Some(sent) = fx["upstream"].as_array().and_then(|u| u.last()) {
        let sent = Captured::from_fixture(sent).body;
        match (fx["credential"]["type"].as_str(), &upstream_model) {
            (Some("kimi" | "kimi-ai"), Some(model)) => assert_eq!(
                crate::json::get(&sent, "model").str(),
                model.as_str(),
                "{name}: upstream model"
            ),
            (Some("devin"), Some(model)) => assert!(
                !model.is_empty() && sent.windows(model.len()).any(|w| w == model.as_bytes()),
                "{name}: upstream model {model:?} is not in Go's request"
            ),
            (Some("meta"), None) => {}
            (provider, model) => panic!("{name}: {provider:?} reported upstream model {model:?}"),
        }
    }
}

/// The reasoning effort of the last translated request reported.
fn translated_effort(log: &UsageLog, events: &[UsageEvent]) -> String {
    match events.iter().rev().find_map(|e| match e {
        UsageEvent::RequestFor(identifier, payload) => Some((identifier.clone(), payload.clone())),
        _ => None,
    }) {
        Some((identifier, payload)) => crate::thinking::extract_translated_reasoning_effort(&payload, &identifier),
        None => log
            .0
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(kind, _, _)| *kind == "request")
            .map(|(_, f, p)| crate::thinking::extract_translated_reasoning_effort(p, f.as_str()))
            .unwrap_or_default(),
    }
}

fn assert_tokens_like_go(name: &str, record: &Value, events: &[UsageEvent], payloads: &[(Format, Vec<u8>)]) {
    let kept = events
        .iter()
        .any(|e| matches!(e, UsageEvent::PublishFailureWithUsage(..)));
    let tokens = if record["failed"].as_bool() == Some(true) && !kept {
        // Go's `PublishFailure` publishes an empty detail: nothing reported may carry tokens.
        let carried: Vec<_> = payloads
            .iter()
            .filter_map(|(f, p)| reported_tokens(*f, p))
            .filter(|t| *t != [0; 4])
            .collect();
        assert!(
            carried.is_empty(),
            "{name}: a failed attempt reported tokens {carried:?}"
        );
        [0; 4]
    } else {
        payloads
            .iter()
            .rev()
            .find_map(|(f, p)| reported_tokens(*f, p))
            .unwrap_or_default()
    };
    let want = ["input_tokens", "output_tokens", "total_tokens", "cached_tokens"].map(|k| record[k].as_i64().unwrap());
    assert_eq!(tokens, want, "{name}: reported tokens (input, output, total, cached)");
}

fn assert_tier_like_go(name: &str, record: &Value, payloads: &[(Format, Vec<u8>)]) {
    // Go's buffer ends with the last non-blank tier it observed (Observe never clears it).
    if let Some(want) = record["service_tier"].as_str() {
        let tier = payloads
            .iter()
            .rev()
            .map(|(_, p)| crate::kimi_http::response_tier(p))
            .find(|t| !t.is_empty())
            .unwrap_or_default();
        assert_eq!(tier, want, "{name}: reported response service tier");
    }
}

fn assert_response_model(name: &str, record: &Value, events: &[UsageEvent], payloads: &[(Format, Vec<u8>)]) {
    // The executors here report a response model either in payloads or through
    // `response_model` (Devin), never both.
    let model = events
        .iter()
        .rev()
        .find_map(|e| match e {
            UsageEvent::ResponseModel(m) => Some(m.trim().to_owned()),
            _ => None,
        })
        .or_else(|| payloads.iter().rev().find_map(|(f, p)| reported_model(*f, p)));
    assert_eq!(
        model.unwrap_or_default(),
        record["response_model"].as_str().unwrap(),
        "{name}: reported response model"
    );
}
