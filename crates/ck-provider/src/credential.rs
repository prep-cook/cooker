//! Runtime credentials.
//!
//! A credential keeps its complete JSON metadata so fields this crate does not know
//! survive a write-back. Providers read it through their own validated views; this type
//! carries only what routing and persistence need (sdk/cliproxy/auth/types.go).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A JSON file in `auth-dir`.
    File(PathBuf),
    /// An entry synthesized from `config.yaml` (for example `claude-api-key[i]`).
    Config { section: String, index: usize },
    /// A runtime-only credential with no file or config entry (Go `runtime_only`): an
    /// AI Studio browser connected to the `/v1/ws` relay, for as long as it stays
    /// connected.
    Runtime,
}

#[derive(Clone)]
pub struct Credential {
    /// Path relative to `auth-dir` for files, as CLIProxyAPI uses.
    pub id: String,
    /// The `type` field: `claude`, `codex`, `antigravity`, ...
    pub provider: String,
    pub source: Source,
    pub disabled: bool,
    /// Email when present, otherwise the provider.
    pub label: String,
    /// Config-derived attributes, never persisted to the credential file.
    pub attributes: BTreeMap<String, String>,
    /// The full credential JSON. Source of truth for provider fields.
    pub metadata: Map<String, Value>,
    /// Store-wide monotonic stamp set on every accepted change, never reused even after
    /// a delete and re-create. Patches against an old revision are rejected.
    pub revision: u64,
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credential")
            .field("id", &self.id)
            .field("provider", &self.provider)
            .field("source", &self.source)
            .field("disabled", &self.disabled)
            .field("label", &self.label)
            .field("attributes", &crate::redact::MASK)
            .field("metadata", &crate::redact::MASK)
            .field("revision", &self.revision)
            .finish()
    }
}

/// The document key that says why the server itself disabled a credential.
pub const DISABLED_REASON: &str = "disabled_reason";
pub(crate) const TERMS_VIOLATION: &str = "terms_violation";

impl Credential {
    /// Disables the credential because the upstream suspended its account for breaking the
    /// terms of service.
    pub fn suspend(&mut self) {
        self.disabled = true;
        self.metadata.insert("disabled".into(), Value::Bool(true));
        self.metadata.insert(DISABLED_REASON.into(), TERMS_VIOLATION.into());
    }

    /// Whether [`Self::suspend`] disabled the credential.
    pub fn suspended(&self) -> bool {
        self.disabled && self.str(DISABLED_REASON) == Some(TERMS_VIOLATION)
    }

    pub fn str(&self, key: &str) -> Option<&str> {
        self.metadata.get(key).and_then(Value::as_str)
    }

    /// The runtime-only `aistudio` credential of a `/v1/ws` relay session (Go
    /// `wsOnConnected`): the channel ID is its ID, label and metadata email.
    pub fn relay_session(channel: &str) -> Self {
        let mut metadata = Map::new();
        metadata.insert("email".into(), Value::String(channel.to_owned()));
        Self {
            id: channel.to_owned(),
            provider: "aistudio".into(),
            source: Source::Runtime,
            disabled: false,
            label: channel.to_owned(),
            attributes: BTreeMap::from([("runtime_only".to_owned(), "true".to_owned())]),
            metadata,
            revision: 0,
        }
    }

    /// Builds a credential from one auth file. Returns `None` for files CLIProxyAPI
    /// ignores here: no `type`, or `gemini-cli` (internal/watcher/synthesizer/file.go).
    pub fn from_file(auth_dir: &Path, path: &Path, metadata: Map<String, Value>) -> Option<Self> {
        let provider = metadata
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if provider.is_empty() || provider == "gemini-cli" {
            return None;
        }
        let id = path
            .strip_prefix(auth_dir)
            .unwrap_or(path)
            .to_string_lossy()
            .into_owned();
        let mut cred = Self {
            id,
            disabled: false,
            label: String::new(),
            provider,
            source: Source::File(path.to_owned()),
            attributes: BTreeMap::new(),
            metadata,
            revision: 0,
        };
        cred.refresh_derived();
        Some(cred)
    }

    /// Recomputes the fields derived from `metadata`. Call after every metadata change.
    pub fn refresh_derived(&mut self) {
        self.disabled = self.metadata.get("disabled").and_then(Value::as_bool).unwrap_or(false);
        // A Copilot account is named by its GitHub login: the sign-in reads no address.
        let login = || self.str("login").filter(|_| self.provider == crate::copilot::PROVIDER);
        self.label = match self.str("email").filter(|email| !email.is_empty()).or_else(login) {
            Some(name) => name.to_owned(),
            None => self.provider.clone(),
        };
    }
}

/// The document fields that name an upstream account. One person can have a quota in each of
/// several organizations, so those belong to the name.
const ACCOUNT_FIELDS: [&str; 6] = [
    "account_uuid",
    "organization_uuid",
    "account_id",
    "user_id",
    "org_id",
    "email",
];

/// The upstream account behind a credential ID, as far as the document names it: a document
/// can be replaced by one of another account under the same ID.
#[derive(Clone)]
pub struct AccountId {
    pub(crate) id: String,
    named: [String; ACCOUNT_FIELDS.len()],
    /// The SHA-256 of its token: this outlives the credential.
    token: Option<[u8; 32]>,
}

impl AccountId {
    pub fn of(credential: &Credential) -> Self {
        let field = |key: &str| credential.str(key).unwrap_or_default().trim().to_owned();
        // The refresh token first: a renewal often keeps it.
        let token = ["refresh_token", "access_token", "api_key", "session_token"]
            .map(field)
            .into_iter()
            .find(|token| !token.is_empty())
            .or_else(|| credential.attributes.get("api_key").cloned());
        Self {
            id: credential.id.clone(),
            named: ACCOUNT_FIELDS.map(field),
            token: token.map(|token| Sha256::digest(token).into()),
        }
    }

    /// Whether both are one account: they hold the same token, or agree on every field that
    /// both state. Where they share no field, only the token can tell.
    pub(crate) fn same(&self, other: &Self) -> bool {
        let mut shared = self
            .named
            .iter()
            .zip(&other.named)
            .filter(|(a, b)| !a.is_empty() && !b.is_empty())
            .peekable();
        if shared.peek().is_none() || (self.token.is_some() && self.token == other.token) {
            return self.token == other.token;
        }
        shared.all(|(a, b)| a == b)
    }
}

/// A change to credential metadata, produced by token refresh or the management API.
#[derive(Clone, Default)]
pub struct MetadataPatch {
    pub set: Map<String, Value>,
    pub remove: Vec<String>,
}

impl std::fmt::Debug for MetadataPatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MetadataPatch")
            .field("set", &crate::redact::MASK)
            .field("remove", &self.remove)
            .finish()
    }
}

impl MetadataPatch {
    pub fn apply(&self, metadata: &mut Map<String, Value>) {
        for key in &self.remove {
            metadata.remove(key);
        }
        for (key, value) in &self.set {
            metadata.insert(key.clone(), value.clone());
        }
    }
}

/// Go `CanonicalCredentialMetadataKey`: the metadata key that a hyphenated spelling, as
/// account files of other tools have it, is stored under.
pub fn canonical_metadata_key(key: &str) -> &str {
    match key {
        "api-key" => "api_key",
        "base-url" => "base_url",
        "disable-cooling" => "disable_cooling",
        "excluded-models" => "excluded_models",
        "fingerprint-profile" => "fingerprint_profile",
        "model-aliases" => "model_aliases",
        "openapi-location" => "openapi_location",
        "openapi-models" => "openapi_models",
        "proxy-url" => "proxy_url",
        "request-retry" => "request_retry",
        "request-scoped-errors" => "request_scoped_errors",
        "tool-prefix-disabled" => "tool_prefix_disabled",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn account(document: Value) -> AccountId {
        let mut document = document.as_object().unwrap().clone();
        document.insert("type".into(), "claude".into());
        AccountId::of(&Credential::from_file(Path::new(""), Path::new("a.json"), document).unwrap())
    }

    #[test]
    fn an_account_is_told_by_its_names_and_else_by_its_token() {
        let named = |token: &str, organization: &str, email: &str| {
            account(json!({"refresh_token": token, "organization_uuid": organization, "email": email}))
        };
        let first = named("fake-1", "org-1", "a@example.com");
        assert!(
            first.same(&named("fake-2", "org-1", "a@example.com")),
            "a renewed token"
        );
        assert!(first.same(&named("fake-2", "", "a@example.com")), "a name left out");
        assert!(
            first.same(&named("fake-1", "org-1", "b@example.com")),
            "a renamed account"
        );
        assert!(
            !first.same(&named("fake-2", "org-1", "b@example.com")),
            "another person"
        );
        assert!(
            !first.same(&named("fake-2", "org-2", "a@example.com")),
            "another organization"
        );
        for key in ["refresh_token", "access_token", "api_key", "session_token"] {
            let unnamed = |token: &str| account(json!({key: token}));
            assert!(unnamed("fake-1").same(&unnamed("fake-1")), "{key}");
            assert!(!unnamed("fake-1").same(&unnamed("fake-2")), "{key}");
        }
    }

    #[test]
    fn hyphenated_metadata_keys_map_to_their_canonical_names() {
        assert_eq!(canonical_metadata_key("base-url"), "base_url");
        assert_eq!(canonical_metadata_key("tool-prefix-disabled"), "tool_prefix_disabled");
        assert_eq!(canonical_metadata_key("base_url"), "base_url");
        assert_eq!(canonical_metadata_key("x-custom"), "x-custom");
    }
}
