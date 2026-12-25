//! Error log listing and download.
use super::files::mod_nanos;
use super::serve::serve_log;
use super::shared::{Refusal, not_found};
use crate::management::api::Management;
use axum::response::Response;

/// Go `GetRequestErrorLogs`: `error-*.log` as `(name, bytes, modified)`, newest first.
/// Unlike Go, whatever `request-log` is set to: the files on disk are listed.
pub(crate) fn error_files(state: &Management) -> Result<Vec<(String, u64, i64)>, Refusal> {
    let entries = match std::fs::read_dir(&state.log_dir) {
        Ok(e) => e,
        Err(e) if not_found(&e) => return Ok(Vec::new()),
        Err(e) => return Err(Refusal::failed(format!("failed to list request error logs: {e}"))),
    };
    let mut files: Vec<(String, u64, i64)> = Vec::new();
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("error-") || name.starts_with("error-obs1-") || !name.ends_with(".log") {
            continue;
        }
        match entry.metadata() {
            Ok(m) => files.push((name, m.len(), mod_nanos(&m).div_euclid(1_000_000_000))),
            Err(e) => return Err(Refusal::failed(format!("failed to read log info for {name}: {e}"))),
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files.sort_by_key(|f| std::cmp::Reverse(f.2));
    Ok(files)
}

/// Go `DownloadRequestErrorLog`.
pub(crate) fn error_file(state: &Management, name: &str) -> Result<Response, Refusal> {
    let name = name.trim();
    if name.is_empty() || name.contains(['/', '\\']) {
        return Err(Refusal::path("invalid log file name"));
    }
    if !name.starts_with("error-") || name.starts_with("error-obs1-") || !name.ends_with(".log") {
        return Err(Refusal::missing("log file not found"));
    }
    serve_log(&state.log_dir, name)
}
