//! `/admin/v0/logs*`: the application log, the error logs and one request's log.
//! What they read and change is in [`crate::management::api::logs`].

use std::sync::Arc;

use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::response::{Json, Response};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use super::{Errors, Link};
use crate::management::api::Management;
use crate::management::api::admin::{AdminError, extract::AdminQuery};
use crate::management::api::logs::{self, Listing, Refusal};

/// What the answer to a clear says.
const CLEARED: &str = "Logs cleared successfully";

/// The part of a listing to answer.
#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
pub(super) struct PageQuery {
    /// Most entries to answer, at least 1; all of them when absent.
    limit: Option<u64>,
    /// `marker` of a `next` link: answers the entries after that one.
    marker: Option<String>,
}

/// The entries of `all` that `query` asks for, and the `next` link of `resource` while some
/// are left.
pub(super) fn page<T>(
    mut all: Vec<T>,
    query: &PageQuery,
    resource: &str,
    id: impl Fn(&T) -> String,
) -> Result<(Vec<T>, Vec<Link>), Refusal> {
    if let Some(marker) = &query.marker {
        let at = all.iter().position(|entry| id(entry) == *marker);
        all.drain(..=at.ok_or_else(|| Refusal::query("invalid marker: no entry has it"))?);
    }
    let limit = match query.limit {
        Some(0) => return Err(Refusal::query("invalid limit: must be greater than zero")),
        Some(limit) => usize::try_from(limit).unwrap_or(usize::MAX),
        None => usize::MAX,
    };
    let mut links = Vec::new();
    if all.len() > limit {
        all.truncate(limit);
        if let Some(last) = all.last() {
            links.push(next(resource, Some(limit), &id(last)));
        }
    }
    Ok((all, links))
}

fn next(resource: &str, limit: Option<usize>, marker: &str) -> Link {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    if let Some(limit) = limit {
        query.append_pair("limit", &limit.to_string());
    }
    query.append_pair("marker", marker);
    Link {
        rel: "next",
        href: format!("{resource}?{}", query.finish()).into(),
    }
}

pub(super) fn refused(state: &Management, refusal: Refusal) -> AdminError {
    let Refusal(status, code, detail) = refusal;
    AdminError::new(state, status, code, &detail)
}

/// Which lines of the application log to answer.
#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
pub(super) struct LogQuery {
    /// Most lines to answer, at least 1; all of them when absent.
    #[param(value_type = Option<u64>)]
    limit: Option<String>,
    /// `marker` of a `next` link: answers the lines written since that answer. `after` is
    /// then ignored.
    marker: Option<String>,
    /// Unix seconds: answers only lines newer than that.
    #[param(value_type = Option<i64>)]
    after: Option<String>,
}

/// Lines of the application log.
#[derive(Serialize, ToSchema)]
pub(crate) struct LogLines {
    /// The lines, oldest first.
    lines: Vec<String>,
    /// `next`: where the following lines are read. Absent while there is no log to follow.
    links: Vec<Link>,
    /// Lines that the read went through, of which `limit` may leave some out.
    line_count: u64,
    /// Unix seconds of the newest line; never older than `after`.
    latest_timestamp: i64,
    /// The `marker` no longer names a place in the log: `lines` start over from the newest.
    marker_reset: bool,
}

/// Application log
///
/// The lines of `main.log` and its rotations. Follow the `next` link to read what was
/// written since. Refused with `logging_disabled` while logging to file is off.
#[utoipa::path(
    get,
    path = "/admin/v0/logs",
    operation_id = "getLogs",
    tag = "logs",
    params(LogQuery),
    responses(
        (status = 200, description = "The lines.", body = LogLines,
            headers(("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 400, response = Errors),
        (status = 500, response = Errors),
    ),
)]
pub(super) async fn read_logs(
    State(state): State<Arc<Management>>,
    AdminQuery(query): AdminQuery<LogQuery>,
) -> Result<Json<LogLines>, AdminError> {
    let text = |value: &Option<String>| value.clone().unwrap_or_default();
    let (marker, after, limit) = (text(&query.marker), text(&query.after), text(&query.limit));
    let read = logs::read_logs(&state, &marker, &after, &limit).await;
    let Listing {
        lines,
        count,
        latest,
        next: resume,
        reset,
    } = read.map_err(|refusal| refused(&state, refusal))?;
    let limit = limit.trim().parse().ok();
    let links = (!resume.is_empty()).then(|| next("logs", limit, &resume));
    Ok(Json(LogLines {
        lines,
        links: links.into_iter().collect(),
        line_count: count as u64,
        latest_timestamp: latest,
        marker_reset: reset,
    }))
}

/// What clearing the logs did.
#[derive(Serialize, ToSchema)]
pub(crate) struct ClearedLogs {
    /// Always true.
    success: bool,
    /// What happened, in words.
    message: &'static str,
    /// Rotated files that were removed. `main.log` is emptied, not removed.
    removed: u64,
}

/// Clear the application log
///
/// Empties `main.log` and removes its rotations. Exempt from a precondition: it discards
/// whatever the log holds by then, so there is no state for a condition to name.
#[utoipa::path(
    delete,
    path = "/admin/v0/logs",
    operation_id = "clearLogs",
    tag = "logs",
    responses(
        (status = 200, description = "The logs are cleared.", body = ClearedLogs,
            headers(("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 400, response = Errors),
        (status = 404, response = Errors),
        (status = 500, response = Errors),
    ),
)]
pub(super) async fn clear_logs(State(state): State<Arc<Management>>) -> Result<Json<ClearedLogs>, AdminError> {
    let removed = logs::clear(&state).map_err(|refusal| refused(&state, refusal))?;
    Ok(Json(ClearedLogs {
        success: true,
        message: CLEARED,
        removed: removed as u64,
    }))
}

/// One error log.
#[derive(Serialize, ToSchema)]
pub(crate) struct ErrorLogFile {
    /// File name, as in the path of its download.
    name: String,
    /// Size in bytes.
    size: u64,
    /// Unix seconds of the last change.
    modified: i64,
}

/// The error logs.
#[derive(Serialize, ToSchema)]
pub(crate) struct ErrorLogFiles {
    /// The files, newest first.
    files: Vec<ErrorLogFile>,
    /// `next`: the following page, while there is one.
    links: Vec<Link>,
}

/// Error logs
///
/// The `error-*.log` files of failed requests.
#[utoipa::path(
    get,
    path = "/admin/v0/logs/errors",
    operation_id = "listErrorLogs",
    tag = "logs",
    params(PageQuery),
    responses(
        (status = 200, description = "The files.", body = ErrorLogFiles,
            headers(("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 400, response = Errors),
        (status = 500, response = Errors),
    ),
)]
pub(super) async fn list_error_logs(
    State(state): State<Arc<Management>>,
    AdminQuery(query): AdminQuery<PageQuery>,
) -> Result<Json<ErrorLogFiles>, AdminError> {
    let listed = logs::error_files(&state).and_then(|files| page(files, &query, "errors", |file| file.0.clone()));
    let (files, links) = listed.map_err(|refusal| refused(&state, refusal))?;
    let files = files
        .into_iter()
        .map(|(name, size, modified)| ErrorLogFile { name, size, modified })
        .collect();
    Ok(Json(ErrorLogFiles { files, links }))
}

/// Download an error log
///
/// The file as an attachment. A name with a path in it is refused.
#[utoipa::path(
    get,
    path = "/admin/v0/logs/errors/{name}",
    operation_id = "downloadErrorLog",
    tag = "logs",
    params(("name" = String, Path, description = "File name from the list of error logs.")),
    responses(
        (status = 200, description = "The file.",
            content((String = "text/x-log"), (String = "text/plain")),
            headers(
                ("X-Request-Id" = String, description = "Id of this request, also in the access log."),
                ("Content-Disposition" = String, description = "`attachment` with the file name."),
            )),
        (status = 400, response = Errors),
        (status = 404, response = Errors),
        (status = 500, response = Errors),
    ),
)]
pub(super) async fn download_error_log(
    State(state): State<Arc<Management>>,
    name: Result<Path<String>, PathRejection>,
) -> Result<Response, AdminError> {
    let Path(name) = name.map_err(|_| refused(&state, Refusal::path("invalid log file name")))?;
    logs::error_file(&state, &name).map_err(|refusal| refused(&state, refusal))
}

/// Download a request's log
///
/// The newest log of the request with this id, as an attachment. Where this server keeps no
/// request records and no log file has the id, the answer is `404` with `records_not_kept`.
#[utoipa::path(
    get,
    path = "/admin/v0/logs/requests/{id}",
    operation_id = "downloadRequestLog",
    tag = "logs",
    params(("id" = String, Path, description = "Request id, as in the application log and `X-Request-Id`.")),
    responses(
        (status = 200, description = "The log.",
            content((String = "text/x-log"), (String = "text/plain"), (String = "application/x-ndjson")),
            headers(
                ("X-Request-Id" = String, description = "Id of this request, also in the access log."),
                ("Content-Disposition" = String, description = "`attachment` with the file name."),
            )),
        (status = 400, response = Errors),
        (status = 404, response = Errors),
        (status = 500, response = Errors),
    ),
)]
pub(super) async fn download_request_log(
    State(state): State<Arc<Management>>,
    id: Result<Path<String>, PathRejection>,
) -> Result<Response, AdminError> {
    let Path(id) = id.map_err(|_| refused(&state, Refusal::path("invalid request ID")))?;
    logs::request_file(&state, &id).map_err(|refusal| refused(&state, refusal))
}
