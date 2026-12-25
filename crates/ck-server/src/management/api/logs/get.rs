//! The log listing.
use super::cursor::{cursor_for_latest, decode_cursor, read_from_cursor};
use super::files::{collect_log_files, parse_timestamp};
use super::read::{MAX_LINE, tail};
use super::shared::{Refusal, Zone, not_found, setting};
use crate::management::api::Management;
use std::path::Path;

/// One read of the application log.
pub(crate) struct Listing {
    pub(crate) lines: Vec<String>,
    /// The lines the read went through, which `limit` may cut.
    pub(crate) count: usize,
    /// Unix seconds of the newest line.
    pub(crate) latest: i64,
    /// The cursor that resumes after `lines`; empty when there is nothing to resume.
    pub(crate) next: String,
    /// The given cursor was stale: `lines` start over from the newest.
    pub(crate) reset: bool,
}

fn listing(lines: Vec<String>, count: usize, latest: i64, next: String, reset: bool) -> Listing {
    Listing {
        lines,
        count,
        latest,
        next,
        reset,
    }
}

fn parse_cutoff(raw: &str) -> i64 {
    raw.trim().parse::<i64>().ok().filter(|v| *v > 0).unwrap_or(0)
}

/// Go `GetLogs`.
pub(crate) async fn read_logs(state: &Management, cursor: &str, after: &str, limit: &str) -> Result<Listing, Refusal> {
    if !setting(state, "logging-to-file") {
        return Err(Refusal::logging_disabled());
    }
    let (cursor, after, limit) = (cursor.trim().to_owned(), after.to_owned(), limit.trim().to_owned());
    let (dir, zone) = (state.log_dir.clone(), state.log_zone);
    state
        .work
        .spawn_blocking(move || get_logs_sync(&dir, &cursor, &after, &limit, zone))
        .await
        .unwrap_or_else(|_| Err(Refusal::failed("internal error")))
}

fn get_logs_sync(dir: &Path, cursor: &str, after: &str, limit: &str, zone: Zone) -> Result<Listing, Refusal> {
    let limit = if limit.is_empty() {
        0
    } else {
        match limit.parse::<i64>() {
            Ok(n) if n > 0 => usize::try_from(n).unwrap_or(usize::MAX),
            Ok(_) => return Err(Refusal::query("invalid limit: must be greater than zero")),
            Err(_) => return Err(Refusal::query("invalid limit: must be a positive integer")),
        }
    };
    let files = match collect_log_files(dir) {
        Ok(f) => f,
        Err(e) if not_found(&e) => {
            let mut latest = parse_cutoff(after);
            if let Some(c) = (!cursor.is_empty()).then(|| decode_cursor(cursor)).flatten() {
                latest = latest.max(c.latest_timestamp);
            }
            return Ok(listing(Vec::new(), 0, latest, String::new(), !cursor.is_empty()));
        }
        Err(e) => return Err(Refusal::failed(format!("failed to list log files: {e}"))),
    };
    let cutoff = parse_cutoff(after);
    let read_error = |e: std::io::Error| Err(Refusal::failed(format!("failed to read log files: {e}")));
    if !cursor.is_empty() {
        return match read_from_cursor(dir, &files, cursor, limit, zone) {
            Err(e) => read_error(e),
            Ok((out, true)) => match tail(&files, limit, out.latest, zone) {
                Ok(t) => {
                    let n = t.lines.len();
                    Ok(listing(t.lines, n, t.latest, t.next, true))
                }
                Err(e) => read_error(e),
            },
            Ok((out, false)) => {
                let n = out.lines.len();
                Ok(listing(out.lines, n, out.latest, out.next, false))
            }
        };
    }
    if cutoff == 0 && limit > 0 {
        return match tail(&files, limit, 0, zone) {
            Ok(t) => {
                let n = t.lines.len();
                Ok(listing(t.lines, n, t.latest, t.next, false))
            }
            Err(e) => read_error(e),
        };
    }
    // Go's accumulator: every line (timestamps gate following continuation lines).
    let (mut lines, mut total, mut latest, mut include) = (std::collections::VecDeque::new(), 0usize, 0i64, false);
    for path in &files {
        let data = match std::fs::read(path) {
            Ok(d) => d,
            Err(e) if not_found(&e) => continue,
            Err(e) => return Err(Refusal::failed(format!("failed to read log file: {e}"))),
        };
        let mut parts: Vec<&[u8]> = data.split(|b| *b == b'\n').collect();
        if parts.last().is_some_and(|l| l.is_empty()) {
            parts.pop();
        }
        for part in parts {
            if part.len() > MAX_LINE {
                return Err(Refusal::failed(
                    "failed to read log file: bufio.Scanner: token too long",
                ));
            }
            let text = String::from_utf8_lossy(part);
            let line = text.trim_end_matches('\r').to_owned();
            total += 1;
            let ts = parse_timestamp(&line, zone);
            latest = latest.max(ts);
            if ts > 0 {
                include = cutoff == 0 || ts > cutoff;
            }
            if cutoff == 0 || include {
                lines.push_back(line);
                if limit > 0 && lines.len() > limit {
                    lines.pop_front();
                }
            }
        }
    }
    if latest == 0 || latest < cutoff {
        latest = cutoff;
    }
    match cursor_for_latest(&files, latest) {
        Ok(next) => Ok(listing(lines.into(), total, latest, next, false)),
        Err(e) => Err(Refusal::failed(format!("failed to prepare log cursor: {e}"))),
    }
}
