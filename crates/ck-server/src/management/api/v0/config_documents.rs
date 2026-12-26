//! `/admin/v0/config`: what reads or writes the configuration as a whole: apply, the
//! effective document, export and import.

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::ToSchema;

use super::Errors;
use super::config::{ConfigReceipt, WriteQuery, replace, tagged, write};
use crate::management::api::admin::extract::{AdminQuery, Conditions, ImportType, LimitedBody};
use crate::management::api::admin::{AdminError, blocking, fail, send};
use crate::management::api::{Management, auth_index, live_auth_indexes};
use crate::store::config_store::{CommitError, Fault, Op, resources};

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(super) struct ExportQuery {
    include_secrets: bool,
}

/// Operations committed together as one revision.
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ConfigApply {
    /// The operations, applied in order.
    ops: Vec<Op>,
    /// Note of the revision, unless the query names one.
    #[serde(default)]
    message: String,
    /// Only answer what the operations would change.
    #[serde(default)]
    dry_run: bool,
}

/// The whole configuration as one document, in the sections of the YAML file, with
/// secrets hidden. A provider and a router entry carry their resource id as `@id`.
#[derive(Serialize, ToSchema)]
#[schema(value_type = std::collections::BTreeMap<String, serde_json::Value>)]
pub(super) struct EffectiveConfig(Value);

/// A versioned export of the resources, which import reads back.
#[derive(Serialize, Deserialize, ToSchema)]
pub(super) struct ConfigExport {
    /// Name of the format.
    format: String,
    /// Version of the format.
    version: u64,
    /// Global revision the export was taken at.
    revision: u64,
    /// The resources.
    resources: Vec<ExportedResource>,
}

/// One resource of an export.
#[derive(Serialize, Deserialize, ToSchema)]
pub(super) struct ExportedResource {
    /// Kind of the resource.
    kind: String,
    /// Name within its kind.
    id: String,
    /// Position in its list.
    #[serde(default)]
    ord: i64,
    /// Free text of the operator.
    #[serde(default)]
    description: String,
    /// The settings of the resource.
    #[schema(value_type = serde_json::Value)]
    spec: Value,
}

/// Apply operations
///
/// All operations are committed together as one revision, or none. `If-Match` names the
/// global revision; `set` and `unset` may also name what they replace.
#[utoipa::path(
    post,
    path = "/admin/v0/config/apply",
    operation_id = "applyConfig",
    tag = "config",
    params(
        ("dry_run" = Option<bool>, Query, description = "Only answer what the operations would change."),
        ("message" = Option<String>, Query, description = "Note of the revision."),
        ("If-Match" = String, Header, description = "The global revision ETag."),
    ),
    request_body(content = ConfigApply, description = "The operations."),
    responses(
        (status = 200, description = "The receipt.", body = ConfigReceipt, headers(
            ("X-Request-Id" = String, description = "Id of this request, also in the access log."),
            ("ETag" = String, description = "The global revision. Absent on a dry run."))),
        (status = 400, response = Errors),
        (status = 404, response = Errors),
        (status = 409, response = Errors),
        (status = 412, response = Errors),
        (status = 422, response = Errors),
        (status = 428, response = Errors),
        (status = 500, response = Errors),
    ),
)]
pub(super) async fn apply_config(
    State(state): State<Arc<Management>>,
    AdminQuery(mut query): AdminQuery<WriteQuery>,
    Conditions { condition, .. }: Conditions<false>,
    bytes: LimitedBody,
) -> Result<Response, AdminError> {
    let apply: ConfigApply = bytes.json(&state, None)?;
    query.dry_run |= apply.dry_run;
    if query.message.is_empty() {
        query.message = apply.message;
    }
    write(state, query, apply.ops, None, condition).await
}

/// Read the effective configuration
///
/// The configuration as one annotated document with secrets hidden. The ETag is the
/// global revision.
#[utoipa::path(
    get,
    path = "/admin/v0/config/effective",
    operation_id = "getEffectiveConfig",
    tag = "config",
    responses(
        (status = 200, description = "The document.", body = EffectiveConfig, headers(
            ("X-Request-Id" = String, description = "Id of this request, also in the access log."),
            ("ETag" = String, description = "The global revision."))),
        (status = 500, response = Errors),
    ),
)]
pub(super) async fn get_effective_config(State(state): State<Arc<Management>>) -> Result<Response, AdminError> {
    blocking(state, |state| {
        let (rev, all) = state.config.snapshot().map_err(|_| AdminError::store(state))?;
        let mut doc = resources::document(&all, true);
        if let Ok((cfg, _)) = resources::config(&all) {
            auth_index::inject(&mut doc, &cfg, &live_auth_indexes(state));
        }
        resources::redact_document(&mut doc);
        Ok(tagged(
            send(state, StatusCode::OK, &EffectiveConfig(doc), Some(rev)),
            rev,
        ))
    })
    .await
}

/// Export the configuration
///
/// Every resource, with secrets hidden unless `include_secrets` asks for them. The ETag
/// is the global revision.
#[utoipa::path(
    get,
    path = "/admin/v0/config/export",
    operation_id = "exportConfig",
    tag = "config",
    params(
        ("include_secrets" = Option<bool>, Query, description = "Answer the stored secrets, not `$secret`."),
    ),
    responses(
        (status = 200, description = "The export.", body = ConfigExport, headers(
            ("X-Request-Id" = String, description = "Id of this request, also in the access log."),
            ("ETag" = String, description = "The global revision."))),
        (status = 400, response = Errors),
        (status = 500, response = Errors),
    ),
)]
pub(super) async fn export_config(
    State(state): State<Arc<Management>>,
    AdminQuery(query): AdminQuery<ExportQuery>,
) -> Result<Response, AdminError> {
    blocking(state, move |state| {
        let (rev, all) = state.config.snapshot().map_err(|_| AdminError::store(state))?;
        if query.include_secrets {
            tracing::warn!("admin api: config exported with secrets");
        }
        let document: ConfigExport = serde_json::from_value(resources::export_json(rev, &all, query.include_secrets))
            .map_err(|_| AdminError::store(state))?;
        Ok(tagged(send(state, StatusCode::OK, &document, Some(rev)), rev))
    })
    .await
}

/// Import a configuration
///
/// Replaces the configuration with a versioned JSON export or an explicitly typed YAML
/// file, at most 16 MiB. `If-Match` names the global revision of the destination; the
/// export's own `revision` is not a condition.
#[utoipa::path(
    post,
    path = "/admin/v0/config/import",
    operation_id = "importConfig",
    tag = "config",
    params(
        ("dry_run" = Option<bool>, Query, description = "Only answer what the import would change."),
        ("message" = Option<String>, Query, description = "Note of the revision."),
        ("If-Match" = String, Header, description = "The global revision ETag."),
    ),
    request_body(
        content((ConfigExport = "application/json"), (String = "application/yaml")),
        description = "An export as JSON, or a config file as YAML."
    ),
    responses(
        (status = 200, description = "The receipt.", body = ConfigReceipt, headers(
            ("X-Request-Id" = String, description = "Id of this request, also in the access log."),
            ("ETag" = String, description = "The global revision. Absent on a dry run."))),
        (status = 400, response = Errors),
        (status = 409, response = Errors),
        (status = 412, response = Errors),
        (status = 415, response = Errors),
        (status = 422, response = Errors),
        (status = 428, response = Errors),
        (status = 500, response = Errors),
    ),
)]
pub(super) async fn import_config(
    State(state): State<Arc<Management>>,
    AdminQuery(query): AdminQuery<WriteQuery>,
    Conditions { condition, .. }: Conditions<false>,
    ImportType(json): ImportType,
    LimitedBody(bytes): LimitedBody,
) -> Result<Response, AdminError> {
    let parsed = if json {
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| AdminError::new(&state, 400, "invalid_body", "invalid JSON request body"))?;
        // The export's source revision is not the destination's If-Match condition.
        resources::import_json(text).map_err(|e| AdminError::import(&state, e))?
    } else {
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| AdminError::new(&state, 400, "invalid_body", "a config file must be UTF-8"))?;
        let (_, current) = state.config.snapshot().map_err(|_| AdminError::store(&state))?;
        resources::import_yaml(text, &current).map_err(|e| match e.downcast::<Fault>() {
            Ok(fault) => fail(&state, &CommitError::refused(fault)),
            Err(_) => AdminError::new(&state, 422, "invalid_config", "invalid YAML configuration"),
        })?
    };
    blocking(state, move |state| {
        replace(state, parsed, &query, || "import".to_owned(), condition)
    })
    .await
}
