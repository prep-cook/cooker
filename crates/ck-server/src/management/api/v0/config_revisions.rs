//! `/admin/v0/config/revisions`: the history of the configuration, and its restore.

use std::num::NonZeroU32;
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::config::{ConfigChange, ConfigReceipt, WriteQuery, replace};
use super::{Errors, Link, config_page};
use crate::management::api::Management;
use crate::management::api::admin::extract::{AdminQuery, Conditions, RevisionPath};
use crate::management::api::admin::{AdminError, blocking, send};
use crate::store::config_store::Revision;

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(super) struct ListQuery {
    limit: Option<NonZeroU32>,
    marker: Option<u64>,
}

/// One revision of the configuration.
#[derive(Serialize, ToSchema)]
pub(super) struct ConfigRevision {
    /// Number of the revision.
    rev: u64,
    /// When it was stored, RFC 3339.
    at: String,
    /// What wrote it.
    actor: String,
    /// Its note.
    message: String,
    /// Digest of the configuration it left, without secrets.
    digest: String,
}

impl From<Revision> for ConfigRevision {
    fn from(r: Revision) -> Self {
        Self {
            rev: r.rev,
            at: r.at,
            actor: r.actor,
            message: r.message,
            digest: r.digest,
        }
    }
}

/// Revisions, newest first.
#[derive(Serialize, ToSchema)]
pub(super) struct ConfigRevisions {
    /// The revisions of this page.
    revisions: Vec<ConfigRevision>,
    /// `next` to the older revisions, `previous` to the newer ones.
    links: Vec<Link>,
}

/// One revision and what it changed.
#[derive(Serialize, ToSchema)]
pub(super) struct ConfigRevisionChanges {
    /// The revision.
    #[serde(flatten)]
    revision: ConfigRevision,
    /// The resources it changed, with secrets hidden.
    changes: Vec<ConfigChange>,
}

/// List configuration revisions
///
/// Newest first, 50 without `limit` and at most 500.
#[utoipa::path(
    get,
    path = "/admin/v0/config/revisions",
    operation_id = "listConfigRevisions",
    tag = "config",
    params(
        ("limit" = Option<u32>, Query, minimum = 1, description = "How many revisions to answer at most."),
        ("marker" = Option<u64>, Query, description = "Answer the revisions older than this one."),
    ),
    responses(
        (status = 200, description = "The revisions.", body = ConfigRevisions, headers(
            ("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 400, response = Errors),
        (status = 500, response = Errors),
    ),
)]
pub(super) async fn list_config_revisions(
    State(state): State<Arc<Management>>,
    AdminQuery(page): AdminQuery<ListQuery>,
) -> Result<Response, AdminError> {
    blocking(state, move |state| {
        let limit = page.limit.map_or(50, NonZeroU32::get).min(500);
        // One more than asked tells whether older ones follow.
        let mut list = state
            .config
            .revisions(limit + 1, page.marker)
            .map_err(|_| AdminError::store(state))?;
        let older = list.len() > limit as usize;
        list.truncate(limit as usize);
        let mut links = Vec::new();
        let link = |rel, marker: Option<u64>| {
            let query = [
                ("limit", page.limit.map(|limit| limit.to_string())),
                ("marker", marker.map(|marker| marker.to_string())),
            ];
            config_page::link(rel, "revisions", &query)
        };
        if let Some(last) = list.last().filter(|_| older) {
            links.push(link("next", Some(last.rev)));
        }
        if let Some(marker) = page.marker {
            // The page before holds the `limit` revisions from the marker up; the one past
            // them is its marker, and the first page needs none.
            let newer = state.config.revision_numbers_from(marker, limit as usize + 1);
            if !newer.is_empty() {
                links.push(link("previous", newer.get(limit as usize).copied()));
            }
        }
        let body = ConfigRevisions {
            revisions: list.into_iter().map(ConfigRevision::from).collect(),
            links,
        };
        Ok(send(state, StatusCode::OK, &body, None))
    })
    .await
}

/// Read a configuration revision
///
/// The revision and what it changed, with secrets hidden.
#[utoipa::path(
    get,
    path = "/admin/v0/config/revisions/{rev}",
    operation_id = "getConfigRevision",
    tag = "config",
    params(("rev" = u64, Path, description = "Number of the revision.")),
    responses(
        (status = 200, description = "The revision.", body = ConfigRevisionChanges, headers(
            ("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 400, response = Errors),
        (status = 404, response = Errors),
        (status = 500, response = Errors),
    ),
)]
pub(super) async fn get_config_revision(
    State(state): State<Arc<Management>>,
    RevisionPath(rev): RevisionPath,
) -> Result<Response, AdminError> {
    blocking(state, move |state| {
        let (revision, changes) = state
            .config
            .revision(rev)
            .map_err(|_| AdminError::store(state))?
            .ok_or_else(|| AdminError::new(state, 404, "not_found", "no such revision"))?;
        let body = ConfigRevisionChanges {
            revision: revision.into(),
            changes: changes.iter().map(ConfigChange::from).collect(),
        };
        Ok(send(state, StatusCode::OK, &body, None))
    })
    .await
}

/// Restore a configuration revision
///
/// Restores historical nonsecret values while retaining secrets still stored now.
/// `If-Match` names the current global revision.
#[utoipa::path(
    post,
    path = "/admin/v0/config/revisions/{rev}/restore",
    operation_id = "restoreConfigRevision",
    tag = "config",
    params(
        ("rev" = u64, Path, description = "Number of the revision to restore."),
        ("dry_run" = Option<bool>, Query, description = "Only answer what the restore would change."),
        ("message" = Option<String>, Query, description = "Note of the revision."),
        ("If-Match" = String, Header, description = "The global revision ETag."),
    ),
    responses(
        (status = 200, description = "The receipt.", body = ConfigReceipt, headers(
            ("X-Request-Id" = String, description = "Id of this request, also in the access log."),
            ("ETag" = String, description = "The global revision. Absent on a dry run."))),
        (status = 400, response = Errors),
        (status = 404, response = Errors),
        (status = 412, response = Errors),
        (status = 422, response = Errors),
        (status = 428, response = Errors),
        (status = 500, response = Errors),
    ),
)]
pub(super) async fn restore_config_revision(
    State(state): State<Arc<Management>>,
    RevisionPath(rev): RevisionPath,
    AdminQuery(query): AdminQuery<WriteQuery>,
    Conditions { condition, .. }: Conditions<false>,
) -> Result<Response, AdminError> {
    blocking(state, move |state| {
        let then = state
            .config
            .state_at(rev)
            .map_err(|_| AdminError::new(state, 404, "not_found", "no such revision"))?;
        replace(state, then, &query, || format!("restore revision {rev}"), condition)
    })
    .await
}
