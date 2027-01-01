//! What the credential operations send and take. Fields are in alphabetical order where the
//! old listing sorted them.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use utoipa::openapi::schema::{AdditionalProperties, ArrayBuilder, SchemaType};
use utoipa::openapi::{ObjectBuilder, RefOr, Schema, Type};
use utoipa::{PartialSchema, ToSchema};

use super::Link;

/// A single credential with its own request settings, including inherited key group settings.
#[derive(Serialize, ToSchema)]
pub(crate) struct CredentialDetail {
    /// The same fields as in the listing.
    #[serde(flatten)]
    pub(crate) credential: Credential,
    /// Model patterns excluded by this credential, without provider defaults.
    pub(crate) excluded_models: Vec<String>,
    /// Custom request header names. Every value is `$secret`.
    pub(crate) headers: BTreeMap<String, String>,
    /// Model prefix, or null when unset.
    #[schema(required = true)]
    pub(crate) prefix: Option<String>,
    /// Proxy setting, or null when unset. Only the password reads as `$secret`. An invalid URL or one
    /// with a query or fragment reads as `$secret` in full.
    #[schema(required = true)]
    pub(crate) proxy_url: Option<String>,
}

/// One credential as the server holds it. It holds no secret; `GET
/// /admin/v0/credentials/{id}/download` returns the stored document.
#[derive(Serialize, ToSchema)]
pub(crate) struct Credential {
    /// The account: an e-mail address, a project or, for an API key, the mask `$secret`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) account: Option<String>,
    /// `oauth` or `api_key`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) account_type: Option<String>,
    /// Index that usage records and other lists name the credential by.
    pub(crate) auth_index: String,
    /// Cooldowns in effect.
    pub(crate) cooldowns: Vec<Cooldown>,
    /// When the server first saw this runtime-only credential. Absent for stored documents.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) created_at: Option<String>,
    /// Whether the credential is switched off.
    pub(crate) disabled: bool,
    /// SHA-256 of the stored document in hexadecimal. A change or a deletion sends it as
    /// `If-Match: "<document_hash>"`. For a credential without a document: of its fields in
    /// memory, or of its key group in the configuration. Absent until a document that has just
    /// changed is loaded.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) document_hash: Option<String>,
    /// E-mail address in the document.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) email: Option<String>,
    /// Failed requests since the server started.
    pub(crate) failed: u64,
    /// Name of the credential in paths: its file name; the full path of a document outside the
    /// credential directory; a name of the server's own for a credential without a document.
    pub(crate) id: String,
    /// Codex: the ChatGPT plan that the ID token states.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) id_token: Option<IdToken>,
    /// Display name.
    pub(crate) label: String,
    /// When the tokens were last refreshed.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) last_refresh: Option<String>,
    /// The latest quota signals by model.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) model_quotas: BTreeMap<String, QuotaObservation>,
    /// File name of the document, or `id` without one.
    pub(crate) name: String,
    /// When the server can retry the credential, in UTC (RFC 3339).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) next_retry_after: Option<String>,
    /// The operator's note.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) note: Option<String>,
    /// Path of the document on the server.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) path: Option<String>,
    /// Priority: a credential with a higher one is chosen first.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) priority: Option<i64>,
    /// Project in the document.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) project_id: Option<String>,
    /// Provider that serves the credential.
    pub(crate) provider: String,
    /// The latest quota signals.
    pub(crate) quota: QuotaObservation,
    /// The last twenty ten-minute windows, oldest first.
    pub(crate) recent_requests: Vec<UsageBucket>,
    /// Further attempts after a failed request.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) request_retry: Option<i64>,
    /// Whether the credential lives in memory only.
    pub(crate) runtime_only: bool,
    /// Codex: whether a Sign in with ChatGPT login can be bound.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) siwc_bind_supported: Option<bool>,
    /// Codex: whether a Sign in with ChatGPT login is bound.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) siwc_bound: Option<bool>,
    /// Codex: when the bound login's access token expires.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) siwc_expires_at: Option<String>,
    /// Size of the document in bytes; 0 without one.
    pub(crate) size: u64,
    /// `file`, or `memory` for a credential without a readable document.
    pub(crate) source: &'static str,
    /// `active`, `disabled` or `error`.
    pub(crate) status: &'static str,
    /// Why the status is what it is; may be empty.
    pub(crate) status_message: &'static str,
    /// Where to verify the account, when the upstream requires it.
    #[schema(required = true)]
    pub(crate) verification_url: Option<String>,
    /// Successful requests since the server started.
    pub(crate) success: u64,
    /// The latest successful quota read, kept in memory for this sign-in.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) reported_quota: Option<crate::management::api::quota_probe::CredentialQuota>,
    /// Whether the server can fetch the account's quota.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) supports_quota: Option<bool>,
    /// Whether the credential cannot be chosen now, though it is not switched off.
    pub(crate) unavailable: bool,
    /// When the document was last written, or the credential last changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) updated_at: Option<String>,
    /// Codex: whether requests use the bound login.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) use_siwc: Option<bool>,
    /// Whether requests go over a WebSocket.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) websockets: Option<bool>,
    /// Weight among credentials of one priority.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) weight: Option<i64>,
}

/// The ChatGPT account that an ID token names.
#[derive(Default, Serialize, ToSchema)]
pub(crate) struct IdToken {
    /// Id of the ChatGPT account.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) chatgpt_account_id: Option<String>,
    /// Start of the subscription, as the token writes it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) chatgpt_subscription_active_start: Option<Value>,
    /// End of the subscription, as the token writes it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) chatgpt_subscription_active_until: Option<Value>,
    /// Name of the plan.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) plan_type: Option<String>,
}

/// One cooldown of a credential.
#[derive(Serialize, ToSchema)]
pub(crate) struct Cooldown {
    /// `credential`, or `model` when it covers one model.
    pub(crate) scope: &'static str,
    /// The model it covers.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) model_key: Option<String>,
    /// `credential_quota`, `quota`, `unauthorized`, `payment_required`, `not_found`,
    /// `transient_error` or `unknown`.
    pub(crate) reason: &'static str,
    /// When it ends, or when the upstream is asked again.
    pub(crate) retry_at: String,
    /// Seconds until `retry_at`.
    pub(crate) remaining_seconds: u64,
    /// The reset that the upstream stated, when `max-trusted-cooldown` cut it short.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) recover_at: Option<String>,
    /// How often the quota wait has grown.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) backoff_level: Option<u32>,
    /// HTTP status that caused it.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) http_status: Option<u16>,
}

/// The requests of one ten-minute window.
#[derive(Serialize, ToSchema)]
pub(crate) struct UsageBucket {
    /// Start of the window in UTC (RFC 3339).
    #[schema(format = DateTime)]
    pub(crate) start: String,
    /// Successful requests.
    pub(crate) success: u64,
    /// Failed requests.
    pub(crate) failed: u64,
}

/// Quota signals seen on real traffic.
#[derive(Default, Serialize, ToSchema)]
pub(crate) struct QuotaObservation {
    /// When they were seen.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) observed_at: Option<String>,
    /// The signals by name, as the provider sent them.
    pub(crate) signals: BTreeMap<String, String>,
}

/// A page of credentials.
#[derive(Serialize, ToSchema)]
pub(crate) struct Credentials {
    /// The credentials.
    pub(crate) credentials: Vec<Credential>,
    /// `next`, when more follow.
    pub(crate) links: Vec<Link>,
    /// When the server read them.
    pub(crate) observed_at: String,
}

/// A model available to a credential before exclusions.
#[derive(Serialize, ToSchema)]
pub(crate) struct CredentialModel {
    /// Name of the model in requests.
    pub(crate) id: String,
    /// The credential or its provider configuration excludes this model.
    pub(crate) excluded: bool,
    /// The credential test accepts this name for a text request. Always false for excluded models.
    pub(crate) testable: bool,
    /// Display name.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) display_name: String,
    /// Provider type.
    #[serde(rename = "type", skip_serializing_if = "String::is_empty")]
    pub(crate) kind: String,
    /// Owner of the model.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) owned_by: String,
}

/// A page of the credential's models, including excluded models.
#[derive(Serialize, ToSchema)]
pub(crate) struct CredentialModels {
    /// The models, in the order they are registered.
    pub(crate) models: Vec<CredentialModel>,
    /// `next`, when more follow.
    pub(crate) links: Vec<Link>,
}

/// What an upload stored.
#[derive(Serialize, ToSchema)]
pub(crate) struct Uploaded {
    /// Ids of the stored credentials.
    pub(crate) saved: Vec<String>,
    /// The files that were refused, when others were stored.
    pub(crate) failed: Vec<RefusedFile>,
}

/// A file of a form that was not stored.
#[derive(Serialize, ToSchema)]
pub(crate) struct RefusedFile {
    /// Name of the file.
    pub(crate) name: String,
    /// Error code from the management error catalog.
    pub(crate) code: &'static str,
    /// Why it was refused.
    pub(crate) detail: String,
}

/// Credentials to delete together, or to switch off or on together. One batch does one of the
/// two.
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CredentialBatch {
    /// The credentials to delete, each named once.
    #[serde(default)]
    pub(crate) deletions: Vec<CredentialDeletion>,
    /// The credentials to switch, each named once. An API key of the configuration is not found.
    #[serde(default)]
    pub(crate) updates: Vec<CredentialUpdate>,
}

/// One credential to delete.
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CredentialDeletion {
    /// Its `id`.
    pub(crate) id: String,
    /// Its `document_hash`. Without it the batch is refused with 428.
    #[serde(default)]
    #[schema(nullable = false, required = true)]
    pub(crate) document_hash: Option<String>,
}

/// One credential to switch off or on.
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CredentialUpdate {
    /// Its `id`.
    pub(crate) id: String,
    /// Its `document_hash`. Without it the batch is refused with 428.
    #[serde(default)]
    #[schema(nullable = false, required = true)]
    pub(crate) document_hash: Option<String>,
    /// Whether the credential is switched off.
    pub(crate) disabled: bool,
}

/// What a batch did.
#[derive(Serialize, ToSchema)]
pub(crate) struct BatchResult {
    /// Number of deleted credentials.
    pub(crate) deleted: usize,
    /// Number of switched credentials.
    pub(crate) updated: usize,
}

/// What a cooldown reset covered.
#[derive(Serialize, ToSchema)]
pub(crate) struct CooldownReset {
    /// The models whose cooldown ended, or every model the credential serves when none was cooling
    /// down.
    pub(crate) models: Vec<String>,
}

/// The fields of a `PATCH`. The handler reads the body itself: a dotted name reaches into an
/// object, and a number is stored as it is written.
pub(crate) struct CredentialPatch;

impl PartialSchema for CredentialPatch {
    fn schema() -> RefOr<Schema> {
        let field = |kind: Type, text: &str| {
            ObjectBuilder::new()
                .schema_type(SchemaType::from_iter([kind, Type::Null]))
                .description(Some(text))
        };
        let rules = ArrayBuilder::new()
            .schema_type(SchemaType::from_iter([Type::Array, Type::Null]))
            .items(ObjectBuilder::new().schema_type(Type::String))
            .description(Some("Models that the credential does not serve."));
        ObjectBuilder::new()
            .description(Some(
                "Fields to write into the credential document. Any other name is stored as given; a dotted \
                 name such as `meta.inner` reaches into an object.",
            ))
            .property(
                "disabled",
                field(
                    Type::Boolean,
                    "Switches the credential off or on. The only field that a \
                 credential of the configuration takes, and only alone.",
                ),
            )
            .property("excluded_models", rules)
            .property(
                "headers",
                field(Type::Object, "Merge request headers. `$secret` keeps a value, an empty string removes it and null clears the map.")
                .additional_properties(Some(ObjectBuilder::new().schema_type(Type::String))),
            )
            .property("note", field(Type::String, "The operator's note."))
            .property("prefix", field(Type::String, "One model prefix without an internal slash, or null to clear it."))
            .property("priority", field(Type::Integer, "Priority."))
            .property("proxy_url", field(Type::String, "Proxy URL, direct or none. A `$secret` password keeps the stored password only for the same scheme, user name, host and port. `$secret` alone keeps the whole setting. Null clears it."))
            .property(
                "request_retry",
                field(Type::Integer, "Further attempts; null or a negative number removes it."),
            )
            .property("weight", field(Type::Integer, "Weight; null removes it."))
            .additional_properties(Some(AdditionalProperties::FreeForm(true)))
            .into()
    }
}

impl ToSchema for CredentialPatch {}

/// How a model thinks.
#[derive(Deserialize, Serialize, ToSchema)]
pub(crate) struct ModelThinking {
    /// Smallest token budget.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    min: Option<i64>,
    /// Largest token budget.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    max: Option<i64>,
    /// Whether a budget of zero is accepted.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    zero_allowed: Option<bool>,
    /// Whether the model may choose the budget.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    dynamic_allowed: Option<bool>,
    /// The `thinking.type` that switches thinking off.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    disable_type: Option<String>,
    /// Names of the effort levels.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    levels: Option<Vec<String>>,
}

/// Request settings of a model.
#[derive(Deserialize, Serialize, ToSchema)]
pub(crate) struct ModelConfig {
    /// Request headers that the model replaces.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    #[schema(value_type = std::collections::HashMap<String, String>)]
    override_header: Map<String, Value>,
}

/// One model of a channel's catalog. Read from the catalog's own spelling of the names.
#[derive(Deserialize, Serialize, ToSchema)]
pub(crate) struct ModelDefinition {
    /// Name of the model in requests.
    pub(crate) id: String,
    /// `model`, or empty.
    object: String,
    /// Release time in Unix seconds, or 0.
    created: i64,
    /// Owner of the model.
    owned_by: String,
    /// Provider type.
    #[serde(rename = "type")]
    kind: String,
    /// Display name.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    display_name: Option<String>,
    /// Name at the provider.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    name: Option<String>,
    /// Version at the provider.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    version: Option<String>,
    /// What the model is for.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    description: Option<String>,
    /// Most input tokens.
    #[serde(alias = "inputTokenLimit", skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    input_token_limit: Option<i64>,
    /// Most output tokens.
    #[serde(alias = "outputTokenLimit", skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    output_token_limit: Option<i64>,
    /// Gemini methods that serve the model.
    #[serde(alias = "supportedGenerationMethods", skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    supported_generation_methods: Option<Vec<String>>,
    /// Tokens that a request and its answer may hold together.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    context_length: Option<i64>,
    /// Most tokens of an answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    max_completion_tokens: Option<i64>,
    /// Request parameters that the model takes.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    supported_parameters: Option<Vec<String>>,
    /// Kinds of input.
    #[serde(alias = "supportedInputModalities", skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    supported_input_modalities: Option<Vec<String>>,
    /// Kinds of output.
    #[serde(alias = "supportedOutputModalities", skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    supported_output_modalities: Option<Vec<String>>,
    /// Whether the model searches the web.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    supports_web_search: Option<bool>,
    /// How the model thinks.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    thinking: Option<ModelThinking>,
    /// Request settings of the model.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    config: Option<ModelConfig>,
}

/// A page of a channel's model catalog.
#[derive(Serialize, ToSchema)]
pub(crate) struct ModelDefinitions {
    /// The channel, in lower case.
    pub(crate) channel: String,
    /// The models.
    pub(crate) models: Vec<ModelDefinition>,
    /// `next`, when more follow.
    pub(crate) links: Vec<Link>,
}
