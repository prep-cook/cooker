//! One log line per attempt:
//! `key=value` fields with the request ID, the client key's id (never its
//! value), the public route, the attempt number, how the candidate was selected (`sticky`,
//! `fresh` or `rebind`), the target entry and upstream model, the status, the elapsed time,
//! the usage or `unreported`, the counted tokens and both quota revisions. Failed attempts
//! also name the upstream error code and type, never the message. The request ID is not a
//! metric label. A request answered before any attempt has one line.

use std::io::Write;
use std::time::Instant;

use ck_data_control::Outcome;
use ck_provider::{exec::ExecError, reported_error::body_log_fields};
use ck_quota::Charge;
use ck_quota::upstream::canonical_model;

/// The fields of one attempt, fixed when it was bound.
pub(crate) struct Line {
    /// The id the access log uses for the client's request; its attempts share it.
    pub request: String,
    pub reference: Option<String>,
    pub route: String,
    pub attempt: u32,
    pub selection: &'static str,
    pub target: String,
    pub began: Instant,
}

fn reference(reference: Option<&str>) -> &str {
    reference.unwrap_or("-")
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_LINES: std::cell::RefCell<Option<Vec<String>>> = const { std::cell::RefCell::new(None) };
}

fn write(line: std::fmt::Arguments<'_>) {
    #[cfg(test)]
    TEST_LINES.with_borrow_mut(|lines| {
        if let Some(lines) = lines {
            lines.push(line.to_string());
        }
    });
    let mut err = std::io::stderr().lock();
    let _ = writeln!(err, "cooker: request {line}");
}

/// Refused before the first attempt or while preparing a retry.
pub(crate) fn refused(request: &str, record: Option<&str>, status: u16, reason: &str) {
    write(format_args!(
        "request_id={request} ref={} status={status} refused={reason}",
        reference(record)
    ));
}

/// Answered locally after admission, before any attempt (body, fence or route errors).
pub(crate) fn local(request: &str, record: Option<&str>, status: u16, began: Instant) {
    write(format_args!(
        "request_id={request} ref={} status={status} elapsed_ms={}",
        reference(record),
        began.elapsed().as_millis()
    ));
}

/// An attempt's finalizer's line once the attempt settled. The route and the target may end
/// in the client's `(thinking)` suffix, which the usage record keeps and this line drops.
pub(crate) fn settled(line: &Line, status: u16, outcome: &Outcome, error: Option<&ExecError>) {
    let charged = outcome.settlement.map_or(0, |settlement| settlement.charge.tokens());
    let usage = match outcome.charge {
        Charge::Reported(tokens) => tokens.to_string(),
        Charge::Unreported => "unreported".to_owned(),
    };
    let upstream = error.map_or_else(String::new, upstream_fields);
    write(format_args!(
        "request_id={} ref={} route={} attempt={} selection={} target={} status={status} elapsed_ms={} usage={usage} charged={charged} live_revision={} saved_revision={}{upstream}",
        line.request,
        reference(line.reference.as_deref()),
        canonical_model(&line.route),
        line.attempt,
        line.selection,
        canonical_model(&line.target),
        line.began.elapsed().as_millis(),
        outcome.revisions.live,
        outcome.revisions.saved,
    ));
}

fn upstream_fields(error: &ExecError) -> String {
    if let Some(detail) = &error.reported_error {
        return format!(" upstream_code={} upstream_type={}", detail.log_code, detail.log_type);
    }
    let (code, kind) = if error.upstream {
        body_log_fields(&error.body)
    } else {
        ("-".into(), "-".into())
    };
    format!(" upstream_code={code} upstream_type={kind}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_log_fields_reject_long_or_non_token_values() {
        let error = ExecError::local(
            400,
            ck_provider::exec::FailureScope::Request,
            serde_json::json!({"error":{"code":"x".repeat(65),"type":"inject\nline","message":"never shown"}})
                .to_string(),
        )
        .from_upstream();
        assert_eq!(upstream_fields(&error), " upstream_code=other upstream_type=other");
        let code = "x".repeat(64);
        let error = ExecError {
            body: serde_json::json!({"error":{"code":code,"type":"Name-1_ok.example"}})
                .to_string()
                .into(),
            ..error
        };
        assert_eq!(
            upstream_fields(&error),
            format!(" upstream_code={code} upstream_type=Name-1_ok.example")
        );
    }
}
