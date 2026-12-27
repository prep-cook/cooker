//! Settings several crates read, each by its name and default in one place.

use serde_yaml_ng::Value;

use crate::{Config, DEFAULT_ERROR_LOG_FILES};

/// `observability.logs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Logs {
    pub debug: bool,
    pub logging_to_file: bool,
    /// `logs-max-total-size-mb`; zero or less sets no limit on the main log.
    pub max_total_size_mb: i64,
    pub request_log: bool,
    /// `error-logs-max-files`, [`DEFAULT_ERROR_LOG_FILES`] when unset or negative.
    pub error_files_max: usize,
}

impl Config {
    /// `requests.proxy-url`, trimmed; empty when unset.
    pub fn proxy_url(&self) -> &str {
        let url = self.document.get("requests").and_then(|r| r.get("proxy-url"));
        url.and_then(Value::as_str).unwrap_or_default().trim()
    }

    /// `server.commercial-mode`: no request logs and no error logs.
    pub fn commercial_mode(&self) -> bool {
        let mode = self.document.get("server").and_then(|s| s.get("commercial-mode"));
        mode.and_then(Value::as_bool) == Some(true)
    }

    pub fn logs(&self) -> Logs {
        let logs = self.document.get("observability").and_then(|o| o.get("logs"));
        let on = |key| logs.and_then(|l| l.get(key)).and_then(Value::as_bool) == Some(true);
        let count = |key| logs.and_then(|l| l.get(key)).and_then(Value::as_i64);
        Logs {
            debug: on("debug"),
            logging_to_file: on("logging-to-file"),
            max_total_size_mb: count("logs-max-total-size-mb").unwrap_or(0),
            request_log: on("request-log"),
            error_files_max: count("error-logs-max-files")
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(DEFAULT_ERROR_LOG_FILES),
        }
    }
}
