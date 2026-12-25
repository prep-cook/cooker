//! One structured `error-*.log` file per failed inference request while `request-log` is
//! off. A file holds the request's own facts and the ones its attempts' log lines name
//! (`crate::log`); nothing a client or an upstream sent is written.

use std::io::{self, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::sync::Arc;

use axum::extract::{MatchedPath, Request, State};
use axum::http::Method;
use axum::middleware::Next;
use axum::response::Response;
use chrono::{Local, SecondsFormat};
use serde::Serialize;
use serde_json::{Value, json};

use super::api::{current_clock, current_request_id};
use super::capture::projection::HttpMethod;
use crate::management::api::Management;

/// `error-logs-max-files` when unset or negative.
const DEFAULT_FILES: usize = 10;

/// One settled attempt.
#[derive(Debug, Serialize)]
pub(crate) struct Attempt {
    pub provider: String,
    pub credential: String,
    pub model: String,
    /// `None` when the failure did not come from an upstream response.
    pub upstream_status: Option<u16>,
    pub error_class: Option<String>,
}

/// Install inside access logging, which assigns the request ID and the clock. Commercial
/// mode writes no request logs and is a startup choice.
pub fn router(management: &Arc<Management>, app: axum::Router) -> axum::Router {
    if management.rt.config().document["server"]["commercial-mode"].as_bool() == Some(true) {
        return app;
    }
    app.layer(axum::middleware::from_fn_with_state(management.clone(), record))
}

fn eligible(request: &Request) -> bool {
    request.method() != Method::GET
        || (matches!(request.uri().path(), "/v1/responses" | "/backend-api/codex/responses")
            && request
                .headers()
                .get("upgrade")
                .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"websocket")))
}

async fn record(State(management): State<Arc<Management>>, request: Request, next: Next) -> Response {
    // Off both when the request arrives and when it completes.
    let request_log = |logs: &serde_yaml_ng::Value| logs["request-log"].as_bool() == Some(true);
    let logged = request_log(&management.rt.config().document["observability"]["logs"]);
    let eligible = eligible(&request);
    // A client can make a method up.
    let method = HttpMethod::from(request.method());
    let response = next.run(request).await;
    let status = response.status().as_u16();
    if !eligible || status < 400 || status == 499 {
        return response;
    }
    // Only inference paths have an ID.
    let Some(id) = current_request_id() else {
        return response;
    };
    let config = management.rt.config();
    let logs = &config.document["observability"]["logs"];
    let max = logs["error-logs-max-files"]
        .as_i64()
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(DEFAULT_FILES);
    if max == 0 || logged || request_log(logs) {
        return response;
    }
    let route = response
        .extensions()
        .get::<MatchedPath>()
        .map_or("unmatched", MatchedPath::as_str);
    let clock = current_clock();
    let now = Local::now();
    let name = format!(
        "error-{}-{}-{}.log",
        route
            .split(['/', '{', '}', '*'])
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("-"),
        now.format("%Y-%m-%dT%H%M%S"),
        &id[id.len().saturating_sub(8)..]
    );
    let facts = json!({
        "time": now.to_rfc3339_opts(SecondsFormat::Millis, false),
        "request_id": id,
        "method": method,
        "route": route,
        "status": status,
        "elapsed_ms": clock.accepted().elapsed().as_millis() as u64,
        "attempts": clock.attempts(),
    });
    let dir = management.log_dir.clone();
    management.work.spawn_blocking(move || {
        if let Err(error) = write(&dir, &name, &facts, max) {
            tracing::warn!("failed to write error log: {error}");
        }
    });
    response
}

fn write(dir: &Path, name: &str, facts: &Value, max: usize) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    // Neither the readers nor `retain` list this name, so no file is seen half written.
    let partial = dir.join(format!(".{name}.tmp"));
    let written = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&partial)
        .and_then(|mut file| file.write_all(format!("{facts:#}\n").as_bytes()))
        .and_then(|()| std::fs::rename(&partial, dir.join(name)));
    if let Err(error) = written {
        let _ = std::fs::remove_file(&partial);
        return Err(error);
    }
    retain(dir, max)
}

/// Keeps the newest `max` error logs, the ones the management API lists.
fn retain(dir: &Path, max: usize) -> io::Result<()> {
    let mut files = std::fs::read_dir(dir)?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !name.starts_with("error-") || name.starts_with("error-obs1-") || !name.ends_with(".log") {
                return None;
            }
            let metadata = entry.metadata().ok()?;
            (!metadata.is_dir()).then(|| (metadata.modified().ok(), entry.path()))
        })
        .collect::<Vec<_>>();
    files.sort_by_key(|file| std::cmp::Reverse(file.0));
    for (_, path) in files.into_iter().skip(max) {
        let _ = std::fs::remove_file(path);
    }
    Ok(())
}
