//! `/admin/v0/config/resources`: one kind as a collection, and one resource of it.

use std::num::NonZeroU32;
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::ToSchema;

use super::config::{ConfigReceipt, ConfigResource, WriteQuery, tagged, write};
use super::{Errors, Link, config_page};
use crate::management::api::Management;
use crate::management::api::admin::extract::{AdminQuery, Conditions, KindPath, LimitedBody, ResourcePath};
use crate::management::api::admin::{AdminError, blocking, error_at, send};
use crate::store::config_store::{Kind, Op, Precondition, Resource};

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(super) struct ListQuery {
    limit: Option<NonZeroU32>,
    marker: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(super) struct SecretQuery {
    include_secrets: bool,
}

/// The resources of one kind.
#[derive(Serialize, ToSchema)]
pub(super) struct ConfigResources {
    /// The resources, in their order, with secrets hidden.
    resources: Vec<ConfigResource>,
    /// `next`, where more resources follow.
    links: Vec<Link>,
}

/// What a resource becomes.
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ConfigResourceBody {
    /// The settings of the resource.
    #[schema(value_type = serde_json::Value)]
    spec: Value,
    /// Position in its list; a new entry without one goes last.
    #[serde(default)]
    ord: Option<i64>,
    /// Free text of the operator; kept when left out.
    #[serde(default)]
    description: Option<String>,
}

/// List configuration resources
///
/// The resources of one kind with secrets hidden, all of them without `limit`. The ETag
/// is the global revision.
#[utoipa::path(
    get,
    path = "/admin/v0/config/resources/{kind}",
    operation_id = "listConfigResources",
    tag = "config",
    params(
        ("kind" = String, Path, description = "`setting`, `provider`, `client-key` or `router`."),
        ("limit" = Option<u32>, Query, minimum = 1, description = "How many resources to answer at most."),
        ("marker" = Option<String>, Query, description = "Id of the last resource of the previous page."),
    ),
    responses(
        (status = 200, description = "The resources.", body = ConfigResources, headers(
            ("X-Request-Id" = String, description = "Id of this request, also in the access log."),
            ("ETag" = String, description = "The global revision."))),
        (status = 400, response = Errors),
        (status = 404, response = Errors),
        (status = 500, response = Errors),
    ),
)]
pub(super) async fn list_config_resources(
    State(state): State<Arc<Management>>,
    KindPath(kind): KindPath,
    AdminQuery(query): AdminQuery<ListQuery>,
) -> Result<Response, AdminError> {
    blocking(state, move |state| {
        let (rev, all) = state.config.snapshot().map_err(|_| AdminError::store(state))?;
        let of_kind: Vec<&Resource> = all.iter().filter(|r| r.kind == kind).collect();
        let (items, next) = config_page::page(of_kind, query.limit, query.marker.as_deref(), |r| &r.id)
            .ok_or_else(|| AdminError::new(state, 400, "invalid_query", "no resource has the marker's id"))?;
        let links = next.map(|marker| {
            let limit = query.limit.map(|limit| limit.to_string());
            config_page::link("next", kind.name(), &[("limit", limit), ("marker", Some(marker))])
        });
        let body = ConfigResources {
            resources: items.into_iter().map(ConfigResource::masked).collect(),
            links: links.into_iter().collect(),
        };
        Ok(tagged(send(state, StatusCode::OK, &body, Some(rev)), rev))
    })
    .await
}

/// Read a configuration resource
///
/// `?include_secrets=true` reveals only this resource, for a client that needs one
/// secret-bearing setting rather than the whole privileged export.
#[utoipa::path(
    get,
    path = "/admin/v0/config/resources/{kind}/{id}",
    operation_id = "getConfigResource",
    tag = "config",
    params(
        ("kind" = String, Path, description = "`setting`, `provider`, `client-key` or `router`."),
        ("id" = String, Path, description = "Name of the resource within its kind."),
        ("include_secrets" = Option<bool>, Query, description = "Answer the stored secrets, not `$secret`."),
    ),
    responses(
        (status = 200, description = "The resource.", body = ConfigResource, headers(
            ("X-Request-Id" = String, description = "Id of this request, also in the access log."),
            ("ETag" = String, description = "The resource's revision, the `If-Match` of a write to it."))),
        (status = 400, response = Errors),
        (status = 404, response = Errors),
        (status = 500, response = Errors),
    ),
)]
pub(super) async fn get_config_resource(
    State(state): State<Arc<Management>>,
    ResourcePath(kind, id): ResourcePath,
    AdminQuery(query): AdminQuery<SecretQuery>,
) -> Result<Response, AdminError> {
    blocking(state, move |state| {
        let (rev, all) = state.config.snapshot().map_err(|_| AdminError::store(state))?;
        let r = all.iter().find(|r| r.kind == kind && r.id == id).ok_or_else(|| {
            AdminError(Box::new(error_at(
                state,
                404,
                "not_found",
                "no such resource",
                Some(&format!("{}/{id}", kind.name())),
                None,
                &[],
            )))
        })?;
        let body = if query.include_secrets {
            tracing::warn!("admin api: {} {id} read with secrets", kind.name());
            ConfigResource::revealed(r)
        } else {
            ConfigResource::masked(r)
        };
        Ok(tagged(send(state, StatusCode::OK, &body, Some(rev)), r.rev))
    })
    .await
}

/// `op` behind the check of the revisions that `condition` names.
fn checked(kind: Kind, id: &str, condition: Option<Precondition>, op: Op) -> Vec<Op> {
    let revisions = match condition {
        Some(Precondition::Revision(rev)) => Some(Some(vec![rev])),
        Some(Precondition::AnyRevision(revs)) => Some(Some(revs)),
        Some(Precondition::Exists) => Some(None),
        None => None,
    };
    let mut ops = Vec::with_capacity(if revisions.is_some() { 2 } else { 1 });
    if let Some(revisions) = revisions {
        ops.push(Op::Check {
            kind: kind.name().into(),
            id: id.into(),
            revisions,
        });
    }
    ops.push(op);
    ops
}

/// Create or replace a configuration resource
///
/// `If-Match` with the resource's revision replaces it, `If-None-Match: *` creates it.
#[utoipa::path(
    put,
    path = "/admin/v0/config/resources/{kind}/{id}",
    operation_id = "putConfigResource",
    tag = "config",
    params(
        ("kind" = String, Path, description = "`setting`, `provider`, `client-key` or `router`."),
        ("id" = String, Path, description = "Name of the resource within its kind."),
        ("dry_run" = Option<bool>, Query, description = "Only answer what the write would change."),
        ("message" = Option<String>, Query, description = "Note of the revision."),
        ("If-Match" = Option<String>, Header, description = "The resource's revision ETag."),
        ("If-None-Match" = Option<String>, Header, description = "`*`, to create the resource."),
    ),
    request_body(content = ConfigResourceBody, description = "The resource."),
    responses(
        (status = 200, description = "The receipt.", body = ConfigReceipt, headers(
            ("X-Request-Id" = String, description = "Id of this request, also in the access log."),
            ("ETag" = String, description = "The resource's revision. Absent on a dry run."))),
        (status = 400, response = Errors),
        (status = 404, response = Errors),
        (status = 409, response = Errors),
        (status = 412, response = Errors),
        (status = 422, response = Errors),
        (status = 428, response = Errors),
        (status = 500, response = Errors),
    ),
)]
pub(super) async fn put_config_resource(
    State(state): State<Arc<Management>>,
    ResourcePath(kind, id): ResourcePath,
    AdminQuery(query): AdminQuery<WriteQuery>,
    Conditions { condition, if_absent }: Conditions<true>,
    bytes: LimitedBody,
) -> Result<Response, AdminError> {
    let key = format!("{}/{id}", kind.name());
    let body: ConfigResourceBody = bytes.json(&state, Some(&key))?;
    let op = Op::Put {
        kind: kind.name().into(),
        id: id.clone(),
        spec: body.spec,
        ord: body.ord,
        description: body.description,
        if_rev: None,
        if_absent,
    };
    write(state, query, checked(kind, &id, condition, op), Some((kind, id)), None).await
}

/// Change a configuration resource
///
/// An RFC 7396 merge patch of the resource's `spec`: `null` removes a key.
#[utoipa::path(
    patch,
    path = "/admin/v0/config/resources/{kind}/{id}",
    operation_id = "patchConfigResource",
    tag = "config",
    params(
        ("kind" = String, Path, description = "`setting`, `provider`, `client-key` or `router`."),
        ("id" = String, Path, description = "Name of the resource within its kind."),
        ("dry_run" = Option<bool>, Query, description = "Only answer what the write would change."),
        ("message" = Option<String>, Query, description = "Note of the revision."),
        ("If-Match" = String, Header, description = "The resource's revision ETag."),
    ),
    request_body(content = serde_json::Value, description = "The merge patch of `spec`."),
    responses(
        (status = 200, description = "The receipt.", body = ConfigReceipt, headers(
            ("X-Request-Id" = String, description = "Id of this request, also in the access log."),
            ("ETag" = String, description = "The resource's revision. Absent on a dry run."))),
        (status = 400, response = Errors),
        (status = 404, response = Errors),
        (status = 409, response = Errors),
        (status = 412, response = Errors),
        (status = 422, response = Errors),
        (status = 428, response = Errors),
        (status = 500, response = Errors),
    ),
)]
pub(super) async fn patch_config_resource(
    State(state): State<Arc<Management>>,
    ResourcePath(kind, id): ResourcePath,
    AdminQuery(query): AdminQuery<WriteQuery>,
    Conditions { condition, .. }: Conditions<false>,
    bytes: LimitedBody,
) -> Result<Response, AdminError> {
    let key = format!("{}/{id}", kind.name());
    let patch = bytes.json(&state, Some(&key))?;
    let op = Op::Patch {
        kind: kind.name().into(),
        id: id.clone(),
        patch,
        if_rev: None,
    };
    write(state, query, checked(kind, &id, condition, op), Some((kind, id)), None).await
}

/// Delete a configuration resource
///
/// `If-Match` with the resource's revision.
#[utoipa::path(
    delete,
    path = "/admin/v0/config/resources/{kind}/{id}",
    operation_id = "deleteConfigResource",
    tag = "config",
    params(
        ("kind" = String, Path, description = "`setting`, `provider`, `client-key` or `router`."),
        ("id" = String, Path, description = "Name of the resource within its kind."),
        ("dry_run" = Option<bool>, Query, description = "Only answer what the write would change."),
        ("message" = Option<String>, Query, description = "Note of the revision."),
        ("If-Match" = String, Header, description = "The resource's revision ETag."),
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
pub(super) async fn delete_config_resource(
    State(state): State<Arc<Management>>,
    ResourcePath(kind, id): ResourcePath,
    AdminQuery(query): AdminQuery<WriteQuery>,
    Conditions { condition, .. }: Conditions<false>,
) -> Result<Response, AdminError> {
    let op = Op::Delete {
        kind: kind.name().into(),
        id: id.clone(),
        if_rev: None,
    };
    write(state, query, checked(kind, &id, condition, op), Some((kind, id)), None).await
}
