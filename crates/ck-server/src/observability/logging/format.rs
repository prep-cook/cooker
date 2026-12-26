//! Go's log line format and the fields it prints.

use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::registry::LookupSpan;

use super::{Entry, fire_hooks};

/// Go `logFieldOrder`: the fields Go prints, in order.
const FIELD_ORDER: &[&str] = &[
    "provider",
    "model",
    "source_id",
    "version",
    "active_version",
    "retired_version",
    "overwritten",
    "mode",
    "budget",
    "level",
    "original_mode",
    "original_value",
    "min",
    "max",
    "clamped_to",
    "error",
    "credential",
    "auth_id",
    "connection",
    "proxy_scheme",
    "remote_transport",
    "media_session_id",
    "call_id",
    "peer",
    "state",
    "reason",
];

/// Go `quotedLogFields`: string values printed with `strconv.Quote`.
const QUOTED_FIELDS: &[&str] = &[
    "credential",
    "auth_id",
    "connection",
    "proxy_scheme",
    "remote_transport",
    "media_session_id",
    "call_id",
    "peer",
    "state",
    "reason",
];

/// Go `LogFormatter`:
/// `[2006-01-02 15:04:05] [reqid8ch] [info ] [file.rs:12] message key=value`.
pub(super) struct GoFormat;

impl<S, N> FormatEvent<S, N> for GoFormat
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(&self, _: &FmtContext<'_, S, N>, mut writer: Writer<'_>, event: &Event<'_>) -> std::fmt::Result {
        let mut fields = Fields::default();
        event.record(&mut fields);
        let now = chrono::Local::now();
        // ponytail: Go's hook drops a non-string request_id; Rust records every
        // request_id value as text.
        let request_id = fields.request_id.clone();
        let level = event.metadata().level();
        let line = format_line(
            now.naive_local(),
            level,
            event.metadata().file().zip(event.metadata().line()),
            fields,
        );
        fire_hooks(&Entry {
            line: &line,
            level: logrus_level(level),
            time: now.fixed_offset(),
            request_id: &request_id,
        });
        writer.write_str(&line)
    }
}

#[derive(Default)]
struct Fields {
    message: String,
    request_id: String,
    /// Name, value and whether the value was a string, in recording order.
    rest: Vec<(&'static str, String, bool)>,
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "message" => self.message = value.to_owned(),
            "request_id" => self.request_id = value.to_owned(),
            name => self.rest.push((name, value.to_owned(), true)),
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        match field.name() {
            "message" => self.message = format!("{value:?}"),
            "request_id" => self.request_id = format!("{value:?}"),
            name => self.rest.push((name, format!("{value:?}"), false)),
        }
    }
}

/// logrus `Level.String()`.
fn logrus_level(level: &Level) -> &'static str {
    match *level {
        Level::ERROR => "error",
        Level::WARN => "warning",
        Level::INFO => "info",
        Level::DEBUG => "debug",
        Level::TRACE => "trace",
    }
}

/// The caller's source path relative to the crate's `src/` directory, so modules that
/// share a file name stay distinguishable (`management/api.rs`, not `api.rs`). A path
/// with no `src/` component is kept whole. Backslashes become `/`.
fn caller_path(file: &str) -> std::borrow::Cow<'_, str> {
    let start = [file.rfind("/src/"), file.rfind("\\src\\")]
        .into_iter()
        .flatten()
        .max()
        .map_or(0, |at| at + "/src/".len());
    let path = &file[start..];
    match path.contains('\\') {
        true => std::borrow::Cow::Owned(path.replace('\\', "/")),
        false => std::borrow::Cow::Borrowed(path),
    }
}

fn format_line(now: chrono::NaiveDateTime, level: &Level, caller: Option<(&str, u32)>, fields: Fields) -> String {
    let request_id = match fields.request_id.trim() {
        "" => "--------",
        // Go `ShortRequestID`: the trailing 8 bytes.
        id => id.get(id.len().saturating_sub(8)..).unwrap_or(id),
    };
    let level = match *level {
        Level::ERROR => "error",
        Level::WARN => "warn",
        Level::INFO => "info",
        Level::DEBUG => "debug",
        Level::TRACE => "trace",
    };
    let mut line = format!("[{}] [{request_id}] [{level:<5}] ", now.format("%Y-%m-%d %H:%M:%S"));
    if let Some((file, number)) = caller {
        line.push_str(&format!("[{}:{number}] ", caller_path(file)));
    }
    // The prefix is cooker's own text. The message and fields are redacted word by word,
    // whatever field carried a credential (owner ruling Settled 60).
    let prefix = line.len();
    line.push_str(fields.message.trim_end_matches(['\r', '\n']));
    let mut rest = fields.rest;
    // ponytail: Go prints only the known fields; Rust call sites also log structured
    // context Go writes into the message, so the other fields follow in call order.
    rest.sort_by_key(|(name, _, _)| FIELD_ORDER.iter().position(|k| k == name).unwrap_or(FIELD_ORDER.len()));
    for (name, value, is_str) in rest {
        if is_str && QUOTED_FIELDS.contains(&name) {
            // ponytail: Rust's string escaping stands in for strconv.Quote; they agree
            // on printable ASCII, quotes, backslashes and \n \r \t.
            line.push_str(&format!(" {name}={value:?}"));
        } else {
            line.push_str(&format!(" {name}={value}"));
        }
    }
    line.push('\n');
    if let std::borrow::Cow::Owned(body) = ck_provider::redact::urls_in(&line[prefix..]) {
        line.truncate(prefix);
        line.push_str(&body);
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(message: &str, request_id: &str, rest: &[(&'static str, &str, bool)]) -> Fields {
        Fields {
            message: message.into(),
            request_id: request_id.into(),
            rest: rest.iter().map(|(n, v, s)| (*n, (*v).to_owned(), *s)).collect(),
        }
    }

    #[test]
    fn caller_path_is_relative_to_src() {
        assert_eq!(
            caller_path("crates/ck-server/src/management/api.rs"),
            "management/api.rs"
        );
        assert_eq!(
            caller_path("C:\\work\\ck-server\\src\\runtime\\state.rs"),
            "runtime/state.rs"
        );
        // The last `/src/` wins when a checkout path contains one too.
        assert_eq!(caller_path("/home/u/src/cooker/crates/ck-server/src/lib.rs"), "lib.rs");
        // No `src/` component: the path stays as given.
        assert_eq!(
            caller_path("/rustc/abc/library/core/lib.rs"),
            "/rustc/abc/library/core/lib.rs"
        );
        assert_eq!(caller_path("lib.rs"), "lib.rs");
    }

    #[test]
    fn lines_follow_go_log_formatter() {
        let now = chrono::NaiveDate::from_ymd_opt(2025, 12, 23)
            .unwrap()
            .and_hms_opt(20, 14, 4)
            .unwrap();
        // Go: [2025-12-23 20:14:04] [debug] [manager.go:524] ... with request id and
        // padded level; warning prints as "warn ".
        assert_eq!(
            format_line(
                now,
                &Level::WARN,
                Some(("crates/x/src/manager.rs", 524)),
                fields("Use API key\r\n", "0198-aaaa-a1b2c3d4", &[])
            ),
            "[2025-12-23 20:14:04] [a1b2c3d4] [warn ] [manager.rs:524] Use API key\n"
        );
        // Files with the same name in different modules stay distinguishable.
        assert_eq!(
            format_line(
                now,
                &Level::WARN,
                Some(("crates/x/src/management/api.rs", 42)),
                fields("m\n", "", &[])
            ),
            "[2025-12-23 20:14:04] [--------] [warn ] [management/api.rs:42] m\n"
        );
        // Known fields in Go's order (model before auth_id; quoted auth_id), others after.
        assert_eq!(
            format_line(
                now,
                &Level::INFO,
                None,
                fields(
                    "done",
                    "",
                    &[
                        ("credentials", "3", false),
                        ("auth_id", "a b", true),
                        ("model", "m", true)
                    ]
                )
            ),
            "[2025-12-23 20:14:04] [--------] [info ] done model=m auth_id=\"a b\" credentials=3\n"
        );
    }
}
