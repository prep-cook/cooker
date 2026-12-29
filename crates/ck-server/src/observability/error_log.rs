//! One structured `error-*.log` file per failed inference request. `request-log` does not
//! stop it: request observations cover only some routes. A file holds the request's own
//! facts and the ones its attempts' log lines name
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

use super::api::current_clock;
use super::capture::projection::HttpMethod;
use crate::management::api::Management;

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
    if management.rt.config().commercial_mode() {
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

/// The HTTP middleware sees only the upgrade, not the responses to later turns.
#[derive(Clone)]
pub(crate) struct SocketLog(Arc<Management>);

impl SocketLog {
    pub(crate) fn turn(&self, path: &str, response: &Response) {
        failed(&self.0, HttpMethod::Get, path, response);
    }
}

async fn record(State(management): State<Arc<Management>>, mut request: Request, next: Next) -> Response {
    if !eligible(&request) {
        return next.run(request).await;
    }
    if request.method() == Method::GET {
        request.extensions_mut().insert(SocketLog(management.clone()));
    }
    // A client can make a method up.
    let method = HttpMethod::from(request.method());
    let response = next.run(request).await;
    let route = response
        .extensions()
        .get::<MatchedPath>()
        .map_or("unmatched", MatchedPath::as_str);
    failed(&management, method, route, &response);
    response
}

fn failed(management: &Management, method: HttpMethod, route: &str, response: &Response) {
    let status = response.status().as_u16();
    if status < 400 || status == 499 {
        return;
    }
    let clock = current_clock();
    let id = clock.request_id();
    let max = management.rt.config().logs().error_files_max;
    if id.is_empty() || max == 0 {
        return;
    }
    let now = Local::now();
    // Turns share the upgrade ID and can fail in the same second.
    let timestamp = if matches!(method, HttpMethod::Get) {
        "%Y-%m-%dT%H%M%S%f"
    } else {
        "%Y-%m-%dT%H%M%S"
    };
    let name = format!(
        "error-{}-{}-{}.log",
        route
            .split(['/', '{', '}', '*'])
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("-"),
        now.format(timestamp),
        &id[id.len().saturating_sub(8)..]
    );
    let mut facts = json!({
        "time": now.to_rfc3339_opts(SecondsFormat::Millis, false),
        "request_id": id,
        "method": method,
        "route": route,
        "status": status,
        "elapsed_ms": clock.accepted().elapsed().as_millis() as u64,
        "attempts": clock.attempts(),
    });
    if let Some(reason) = response.extensions().get::<crate::inference::errors::Refusal>() {
        facts["refused"] = reason.code.into();
    }
    let dir = management.log_dir.clone();
    management.work.spawn_blocking(move || {
        if let Err(error) = write(&dir, &name, &facts, max) {
            tracing::warn!("failed to write error log: {error}");
        }
    });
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

#[cfg(test)]
mod tests {
    use axum::{Router, body::Body, http::StatusCode, routing::post};
    use tower::ServiceExt as _;

    use super::*;
    use crate::management::api::Options;
    use crate::store::config_store::ConfigStore;

    #[tokio::test]
    async fn failed_requests_write_error_logs_with_request_logging_on_unless_the_limit_is_zero() {
        for max in [0, 1] {
            let config = format!("observability: {{logs: {{request-log: true, error-logs-max-files: {max}}}}}\n");
            let rt = crate::testing::runtime(&config).await;
            let dir = tempfile::tempdir().unwrap();
            let management = Management::with_options(
                rt.clone(),
                Arc::new(ConfigStore::memory_with(&config)),
                Options {
                    log_dir: Some(dir.path().to_owned()),
                    ..Options::default()
                },
            );
            let app = Router::new().route("/v1/chat/completions", post(|| async { StatusCode::BAD_REQUEST }));
            let app = crate::observability::api::router(&rt, router(&management, app));
            let request = Request::post("/v1/chat/completions").body(Body::empty()).unwrap();
            assert_eq!(app.oneshot(request).await.unwrap().status(), StatusCode::BAD_REQUEST);
            management.shutdown().await;
            let files = std::fs::read_dir(dir.path())
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert_eq!(files.len(), max);
            if let Some(file) = files.first() {
                let facts: Value = serde_json::from_slice(&std::fs::read(file.path()).unwrap()).unwrap();
                assert_eq!(facts["status"], 400);
            }
        }
    }
}
