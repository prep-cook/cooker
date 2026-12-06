//! One log line per attempt (slice-1-plan §3 step 15, slice-2-plan §3 R10, design §13):
//! `key=value` fields with the request ID, the control-key record reference (never a key
//! value), the public route, the attempt number, how the candidate was selected (`sticky`,
//! `fresh` or `rebind`), the target entry and upstream model, the status, the elapsed time,
//! the usage or `unreported`, the deducted tokens and both quota revisions. Nothing a client
//! or an upstream sent is written, so no key and no session can reach the log; the request
//! ID is not a metric label. A request answered before any attempt has one line.

use std::io::Write;
use std::time::Instant;

use ck_data_control::{Outcome, RequestId};
use ck_quota::Charge;

/// The fields of one attempt, fixed when it was bound.
pub(crate) struct Line {
    pub request: RequestId,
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

fn write(line: std::fmt::Arguments<'_>) {
    let mut err = std::io::stderr().lock();
    let _ = writeln!(err, "cooker: request {line}");
}

/// Refused before the body was read; `request` is `None` when no ID was free.
pub(crate) fn refused(request: Option<RequestId>, record: Option<&str>, status: u16, reason: &str) {
    let id = request.map_or_else(|| "-".to_owned(), |id| id.to_string());
    write(format_args!(
        "request_id={id} ref={} status={status} refused={reason}",
        reference(record)
    ));
}

/// Answered locally after admission, before any attempt (body, fence or route errors).
pub(crate) fn local(request: RequestId, record: Option<&str>, status: u16, began: Instant) {
    write(format_args!(
        "request_id={request} ref={} status={status} elapsed_ms={}",
        reference(record),
        began.elapsed().as_millis()
    ));
}

/// An attempt's finalizer's line once the attempt settled.
pub(crate) fn settled(line: &Line, status: u16, outcome: &Outcome) {
    let charged = match &outcome.settlement {
        Some(Ok(settlement)) => settlement.charge.tokens(),
        _ => 0,
    };
    let usage = match outcome.charge {
        Charge::Reported(tokens) => tokens.to_string(),
        Charge::Unreported => "unreported".to_owned(),
    };
    let settlement = match &outcome.settlement {
        Some(Err(error)) => format!(" settle_error={error:?}"),
        _ => String::new(),
    };
    write(format_args!(
        "request_id={} ref={} route={} attempt={} selection={} target={} status={status} elapsed_ms={} usage={usage} charged={charged} live_revision={} saved_revision={}{settlement}",
        line.request,
        reference(line.reference.as_deref()),
        line.route,
        line.attempt,
        line.selection,
        line.target,
        line.began.elapsed().as_millis(),
        outcome.revisions.live,
        outcome.revisions.saved,
    ));
}
