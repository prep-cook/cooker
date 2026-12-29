//! `/admin/v0/config`: the config as resources ([`crate::store::config_store`]).
//!
//! - `GET /config/resources/{kind}`, `GET|PUT|PATCH|DELETE /config/resources/{kind}/{id}`.
//! - `POST /config/apply`: operations committed together as one revision.
//! - `GET /config/effective`: the annotated, secret-masked config document.
//! - `GET /config/revisions[/{rev}]`, `POST /config/revisions/{rev}/restore`.
//! - `GET /config/export`, `POST /config/import`: a versioned resource export or a YAML
//!   config.
//!
//! Every write names what it changes as it was read, and is refused with 428 without it
//! and with 412 when it is stale: a resource its own revision in `If-Match`, or
//! `If-None-Match: *` for a new one; apply, import and restore the global revision, a
//! wildcard being insufficient. The condition is checked inside the write transaction,
//! including dry runs. Writes accept `?dry_run=true` and `?message=`.
//! Resource reads mask secrets.

use std::sync::Arc;

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::routing::MethodRouter;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::ToSchema;
use utoipa_axum::router::{OpenApiRouter, UtoipaMethodRouterExt};
use utoipa_axum::routes;

use super::{config_documents, config_resources, config_revisions, credential_sources};
use crate::management::api::Management;
use crate::management::api::admin::{AdminError, blocking, fail, send};
use crate::store::config_store::{Change, Committed, Kind, Op, Precondition, Resource, resources};

const ACTOR: &str = "admin-api";

/// The operations of the configuration and the credential sources, each behind `guard`.
pub(super) fn operations(
    guard: &impl Fn(MethodRouter<Arc<Management>>) -> MethodRouter<Arc<Management>>,
) -> OpenApiRouter<Arc<Management>> {
    OpenApiRouter::new()
        .routes(routes!(config_resources::list_config_resources).map(guard))
        .routes(
            routes!(
                config_resources::get_config_resource,
                config_resources::put_config_resource,
                config_resources::patch_config_resource,
                config_resources::delete_config_resource
            )
            .map(guard),
        )
        .routes(routes!(config_documents::apply_config).map(guard))
        .routes(routes!(config_documents::get_effective_config).map(guard))
        .routes(routes!(config_documents::export_config).map(guard))
        .routes(routes!(config_documents::import_config).map(guard))
        .routes(routes!(config_revisions::list_config_revisions).map(guard))
        .routes(routes!(config_revisions::get_config_revision).map(guard))
        .routes(routes!(config_revisions::restore_config_revision).map(guard))
        .routes(routes!(credential_sources::list_credential_sources).map(guard))
        .routes(routes!(credential_sources::batch_credential_sources).map(guard))
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(super) struct WriteQuery {
    pub(super) dry_run: bool,
    pub(super) message: String,
}

/// One configuration resource.
#[derive(Serialize, ToSchema)]
pub(super) struct ConfigResource {
    /// Kind of the resource: `setting`, `provider`, `client-key` or `router`.
    #[schema(value_type = String)]
    kind: Kind,
    /// Name within its kind.
    id: String,
    /// Position in its list; 0 for a kind without an order.
    ord: i64,
    /// Revision that last wrote it: its ETag, and the `If-Match` of a write to it.
    rev: u64,
    /// Revision that created it.
    created_rev: u64,
    /// Free text of the operator.
    description: String,
    /// Secrets read as `$secret` unless requested. In `proxy-url` only the password is masked
    /// unless the URL is invalid or contains a query or fragment. Keep the scheme, user name,
    /// host and port unchanged to reuse a masked password.
    #[schema(value_type = serde_json::Value)]
    spec: Value,
    /// Of a `client-key`, what tells the key from another: an ellipsis and its last four
    /// characters, only the ellipsis for a key of under 12 characters.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    masked_key: Option<String>,
    /// The keys of a `provider` that has any, in the order of `spec.keys`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    keys: Vec<ProviderKey>,
}

/// One key of a provider.
#[derive(Serialize, ToSchema)]
pub(super) struct ProviderKey {
    /// The `@id` of the entry in `spec.keys`, where it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    id: Option<String>,
    /// An ellipsis and the last four characters of the key, only the ellipsis for a key of
    /// under 12 characters.
    masked_key: String,
}

fn provider_keys(resource: &Resource) -> Vec<ProviderKey> {
    let keys = match resource.kind {
        Kind::Provider => resource.spec.get("keys").and_then(Value::as_array),
        _ => None,
    };
    (keys.into_iter().flatten())
        .filter_map(|entry| {
            Some(ProviderKey {
                id: entry.get("@id").and_then(Value::as_str).map(str::to_owned),
                masked_key: resources::masked_key(entry.get("api-key")?.as_str()?),
            })
        })
        .collect()
}

impl ConfigResource {
    /// `resource` as it is stored, secrets included.
    pub(super) fn revealed(resource: &Resource) -> Self {
        let r = resource.clone();
        let client_key = match r.kind {
            Kind::ClientKey => r.spec.get("key").and_then(Value::as_str),
            _ => None,
        };
        Self {
            masked_key: client_key.map(resources::masked_key),
            keys: provider_keys(&r),
            kind: r.kind,
            id: r.id,
            ord: r.ord,
            rev: r.rev,
            created_rev: r.created_rev,
            description: r.description,
            spec: r.spec,
        }
    }

    pub(super) fn masked(resource: &Resource) -> Self {
        Self {
            spec: resources::spec_for_read(resource),
            ..Self::revealed(resource)
        }
    }
}

/// What a revision changed in one resource, with secrets hidden.
#[derive(Serialize, ToSchema)]
pub(super) struct ConfigChange {
    /// Kind of the resource.
    #[schema(value_type = String)]
    kind: Kind,
    /// Name within its kind.
    id: String,
    /// `ord`, `description` and `spec` before the change; null for a creation.
    #[schema(value_type = Option<serde_json::Value>)]
    before: Option<Value>,
    /// `ord`, `description` and `spec` after the change; null for a deletion.
    #[schema(value_type = Option<serde_json::Value>)]
    after: Option<Value>,
}

impl From<&Change> for ConfigChange {
    fn from(change: &Change) -> Self {
        Self {
            kind: change.kind,
            id: change.id.clone(),
            before: change.before.clone(),
            after: change.after.clone(),
        }
    }
}

/// The receipt of a configuration write.
#[derive(Serialize, ToSchema)]
pub(super) struct ConfigReceipt {
    /// Global revision of the stored configuration after the write; of the one it found
    /// when nothing was written.
    revision: u64,
    /// Whether a revision was stored: false for a dry run and for a write without changes.
    written: bool,
    /// Whether the request only asked what it would change.
    dry_run: bool,
    /// What the write changes, with secrets hidden.
    changes: Vec<ConfigChange>,
    /// Whether a changed listener, TLS or proxy setting waits for a restart.
    restart_required: bool,
    /// The written resource, on a write to one resource that leaves it in place.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    resource: Option<ConfigResource>,
}

pub(super) fn tagged(mut response: Response, rev: u64) -> Response {
    let etag = HeaderValue::try_from(format!("\"{rev}\"")).expect("digits");
    response.headers_mut().insert(header::ETAG, etag);
    response
}

pub(super) fn answer(
    state: &Management,
    done: &Committed,
    restart: bool,
    resource: Option<&Resource>,
    dry_run: bool,
) -> Response {
    let body = ConfigReceipt {
        revision: done.rev,
        written: done.written,
        dry_run,
        changes: done.changes.iter().map(ConfigChange::from).collect(),
        restart_required: restart,
        resource: resource.map(ConfigResource::masked),
    };
    let response = send(state, StatusCode::OK, &body, Some(done.rev));
    if dry_run {
        // The candidate body is not the persisted representation of its revision.
        response
    } else {
        tagged(response, resource.map_or(done.rev, |r| r.rev))
    }
}

/// Commits `ops` as one revision under `condition`, the global one; `target` is the
/// resource a resource route writes, whose own condition is one of `ops`.
pub(super) async fn write(
    state: Arc<Management>,
    query: WriteQuery,
    ops: Vec<Op>,
    target: Option<(Kind, String)>,
    condition: Option<Precondition>,
) -> Result<Response, AdminError> {
    blocking(state, move |state| {
        let (done, restart) = state
            .commit_with(|store| store.commit_if(&ops, ACTOR, &query.message, query.dry_run, condition))
            .map_err(|mut e| {
                if e.fault.resource.is_none() {
                    e.fault.resource = target.as_ref().map(|(kind, id)| format!("{}/{id}", kind.name()));
                }
                fail(state, &e)
            })?;
        let resource = target
            .as_ref()
            .and_then(|(kind, id)| done.resources.iter().find(|r| r.kind == *kind && r.id == *id));
        Ok(answer(state, &done, restart, resource, query.dry_run))
    })
    .await
}

/// Replaces the whole configuration with `next` as one revision under `condition`.
pub(super) fn replace(
    state: &Management,
    next: Vec<Resource>,
    query: &WriteQuery,
    default_message: impl FnOnce() -> String,
    condition: Option<Precondition>,
) -> Result<Response, AdminError> {
    let message = if query.message.is_empty() {
        default_message()
    } else {
        query.message.clone()
    };
    let (done, restart) = state
        .commit_with(|store| store.replace_if(next, ACTOR, &message, query.dry_run, condition))
        .map_err(|e| fail(state, &e))?;
    Ok(answer(state, &done, restart, None, query.dry_run))
}
