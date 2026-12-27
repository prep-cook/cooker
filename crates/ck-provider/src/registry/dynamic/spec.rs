//! What a credential registers and how it is described.

use super::*;

/// One model definition (Go `registry.ModelInfo`), typed for rendering.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Spec {
    pub id: String,
    #[serde(skip)]
    pub metadata_model_id: String,
    pub object: String,
    pub created: i64,
    pub owned_by: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub display_name: String,
    pub name: String,
    pub version: String,
    pub description: String,
    #[serde(rename = "inputTokenLimit")]
    pub input_token_limit: i64,
    #[serde(rename = "outputTokenLimit")]
    pub output_token_limit: i64,
    #[serde(rename = "supportedGenerationMethods")]
    pub supported_generation_methods: Vec<String>,
    pub context_length: i64,
    #[serde(skip)]
    pub max_context_length: i64,
    pub max_completion_tokens: i64,
    pub max_non_streaming_output_tokens: u32,
    pub supported_parameters: Vec<String>,
    pub supported_endpoints: Vec<String>,
    #[serde(rename = "supportedInputModalities")]
    pub supported_input_modalities: Vec<String>,
    #[serde(rename = "supportedOutputModalities")]
    pub supported_output_modalities: Vec<String>,
    pub thinking: Option<ThinkingSupport>,
    pub support_configuration_update: bool,
    /// Go `SupportsWebSearch` (Antigravity models whose upstream lists web search).
    pub supports_web_search: bool,
    #[serde(skip)]
    pub is_compat: bool,
    #[serde(skip)]
    pub user_defined: bool,
    /// Go `ExplicitThinking`: a config model that set `thinking` (the Codex client
    /// catalog lets it narrow the advertised reasoning levels).
    #[serde(skip)]
    pub explicit_thinking: bool,
    /// Go `ExplicitInputModalities`: an OpenAI-compatible model that set
    /// `input-modalities`.
    #[serde(skip)]
    pub explicit_input_modalities: bool,
    /// Go `NativeCapabilities.WebSearch` from the static catalog (`native_capabilities`),
    /// `None` when unknown.
    #[serde(skip)]
    pub native_web_search: Option<bool>,
    /// Presence of provider-declared presentation fields. Never used for routing.
    #[doc(hidden)]
    #[serde(skip)]
    pub listing_presence: u8,
}

impl Spec {
    pub(crate) fn from_static(info: &ModelInfo) -> Self {
        let raw = super::super::go_integers(&info.raw);
        let mut spec = serde_json::from_value(Value::Object(raw)).unwrap_or_else(|_| Self {
            id: info.id.clone(),
            kind: info.kind.clone(),
            ..Self::default()
        });
        spec.native_web_search = native_web_search(info);
        spec.listing_presence = listing_presence(&info.raw, &[]);
        spec
    }

    /// The shared-contract view, for translators and executors.
    pub fn to_info(&self) -> ModelInfo {
        let mut raw = Map::new();
        raw.insert("id".into(), self.id.clone().into());
        raw.insert("object".into(), "model".into());
        raw.insert("created".into(), self.created.into());
        raw.insert("owned_by".into(), self.owned_by.clone().into());
        raw.insert("type".into(), self.kind.clone().into());
        let mut put = |k: &str, v: Value| {
            let empty = match &v {
                Value::String(s) => s.is_empty(),
                Value::Number(n) => n.as_i64() == Some(0),
                Value::Array(a) => a.is_empty(),
                Value::Bool(b) => !b,
                _ => false,
            };
            if !empty {
                raw.insert(k.into(), v);
            }
        };
        put("supported_endpoints", self.supported_endpoints.clone().into());
        put("display_name", self.display_name.clone().into());
        put("name", self.name.clone().into());
        put("version", self.version.clone().into());
        put("description", self.description.clone().into());
        put("inputTokenLimit", self.input_token_limit.into());
        put("outputTokenLimit", self.output_token_limit.into());
        put(
            "supportedGenerationMethods",
            self.supported_generation_methods.clone().into(),
        );
        put("context_length", self.context_length.into());
        put("max_context_length", self.max_context_length.into());
        put("max_completion_tokens", self.max_completion_tokens.into());
        put(
            "max_non_streaming_output_tokens",
            self.max_non_streaming_output_tokens.into(),
        );
        put("supported_parameters", self.supported_parameters.clone().into());
        put(
            "supportedInputModalities",
            self.supported_input_modalities.clone().into(),
        );
        put(
            "supportedOutputModalities",
            self.supported_output_modalities.clone().into(),
        );
        put("support_configuration_update", self.support_configuration_update.into());
        put("supports_web_search", self.supports_web_search.into());
        put("is_compat", self.is_compat.into());
        // Config `models[]` entries: thinking passes through unvalidated (thinking.IsUserDefinedModel).
        put("user_defined", self.user_defined.into());
        // Such an entry that declares levels still has a suffix level snapped to them.
        put("explicit_thinking", self.explicit_thinking.into());
        if let Some(t) = &self.thinking {
            raw.insert("thinking".into(), thinking_value(t));
        }
        ModelInfo::from_raw(raw).expect("spec renders a valid model")
    }
}

/// Go's JSON for a `ThinkingSupport` (`omitempty` on every field).
pub fn thinking_value(t: &ThinkingSupport) -> Value {
    let mut m = Map::new();
    for (k, v) in [("min", t.min), ("max", t.max)] {
        if v != 0 {
            m.insert(k.into(), v.into());
        }
    }
    if t.zero_allowed {
        m.insert("zero_allowed".into(), true.into());
    }
    if t.dynamic_allowed {
        m.insert("dynamic_allowed".into(), true.into());
    }
    if !t.disable_type.is_empty() {
        m.insert("disable_type".into(), t.disable_type.clone().into());
    }
    if !t.levels.is_empty() {
        m.insert("levels".into(), t.levels.clone().into());
    }
    Value::Object(m)
}

/// Go `IsCodexUseSIWC`, for any provider: a `use_siwc` attribute that
/// `strconv.ParseBool` reads as true, else the metadata flag (`parseBoolAny`: a bool, a
/// string `ParseBool` accepts, or a non-zero number).
pub fn uses_siwc(c: &Credential) -> bool {
    fn parse_bool(s: &str) -> Option<bool> {
        match s {
            "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
            "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
            _ => None,
        }
    }
    if c.attributes.get("use_siwc").and_then(|v| parse_bool(v.trim())) == Some(true) {
        return true;
    }
    match c.metadata.get("use_siwc") {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => parse_bool(s.trim()).unwrap_or(false),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        _ => false,
    }
}

/// Go `Auth.AuthKind()` (sdk/cliproxy/auth/classification.go): a true `use_siwc`
/// (`oauth`, 7b0319fb), a recognised `auth_kind` attribute, then a recognised
/// `auth_kind` metadata string, then a non-empty `api_key` attribute (`apikey`), then
/// OAuth token metadata (`oauth`). Unrecognised kinds fall through to the next source.
pub fn auth_kind(c: &Credential) -> Option<&'static str> {
    if uses_siwc(c) {
        return Some("oauth");
    }
    let normalize = |s: &str| match s.trim().go_lower().as_str() {
        "apikey" | "api_key" | "api-key" => Some("apikey"),
        "oauth" | "oauth2" => Some("oauth"),
        _ => None,
    };
    if let Some(kind) = c.attributes.get("auth_kind").and_then(|s| normalize(s)) {
        return Some(kind);
    }
    if let Some(kind) = c.str("auth_kind").and_then(normalize) {
        return Some(kind);
    }
    if c.attributes.get("api_key").is_some_and(|k| !k.trim().is_empty()) {
        return Some("apikey");
    }
    let oauth = [
        "access_token",
        "refresh_token",
        "id_token",
        "email",
        "token_type",
        "expires_at",
        "expired",
    ]
    .iter()
    .any(|k| c.str(k).is_some_and(|v| !v.trim().is_empty()))
        // A token object, a Sign in with ChatGPT section (7b0319fb) or a Vertex service
        // account (d9451cb6).
        || ["token", "siwc", "service_account"].iter().any(|k| {
            c.metadata
                .get(*k)
                .and_then(Value::as_object)
                .is_some_and(|t| !t.is_empty())
        });
    oauth.then_some("oauth")
}

/// Go `Auth.AccountInfo()`: the account kind and value request logs print. OAuth
/// reports the trimmed metadata `email`, else (d9451cb6) the service account's
/// `client_email`; an API key the trimmed `api_key` attribute; an unclassified
/// credential reports nothing.
pub fn account_info(c: &Credential) -> (&'static str, String) {
    fn trimmed(v: Option<&Value>) -> Option<&str> {
        v.and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty())
    }
    match auth_kind(c) {
        Some("oauth") => (
            "oauth",
            trimmed(c.metadata.get("email"))
                .or_else(|| trimmed(c.metadata.get("service_account").and_then(|sa| sa.get("client_email"))))
                .unwrap_or_default()
                .to_owned(),
        ),
        Some("apikey") => (
            "api_key",
            c.attributes
                .get("api_key")
                .map(|k| k.trim().to_owned())
                .unwrap_or_default(),
        ),
        _ => ("", String::new()),
    }
}

/// `auth.AuthKind() == AuthKindAPIKey`.
pub fn is_api_key(c: &Credential) -> bool {
    auth_kind(c) == Some("apikey")
}

/// Go `openAICompatInfoFromAuth`: a `compat_name` or the `openai-compatibility`
/// provider. A `provider_key` alone does not count; Vertex API keys carry one.
pub(super) fn openai_compat(c: &Credential) -> bool {
    c.attributes.get("compat_name").is_some_and(|v| !v.trim().is_empty())
        || c.provider.trim().go_eq_fold("openai-compatibility")
}

/// The provider key a credential registers and is scheduled under. For an
/// OpenAI-compatible credential, Go `registerModelsForAuth` takes a `provider_key`
/// lowercased as written, and otherwise the `openAICompatInfoFromAuth` key: the
/// `compat_name`, or else the label, through `util.OpenAICompatibleProviderKey`. A
/// `provider_key` of `openai-compatibility` gives way to the bare, lowercased `compat_name`.
pub fn provider_key(c: &Credential) -> String {
    if !openai_compat(c) {
        return c.provider.trim().go_lower();
    }
    let attr = |key: &str| c.attributes.get(key).map(|s| s.trim()).filter(|s| !s.is_empty());
    match (attr("provider_key").map(|k| k.go_lower()), attr("compat_name")) {
        (Some(key), Some(name)) if key == "openai-compatibility" => name.go_lower(),
        (Some(key), _) => key,
        (None, name) => crate::credentials::openai_compat_provider(name.unwrap_or(c.label.trim())),
    }
}

/// The authoritative `prefix` (attributes first, then file metadata).
pub fn credential_prefix(c: &Credential) -> &str {
    c.attributes
        .get("prefix")
        .map(String::as_str)
        .or_else(|| c.str("prefix"))
        .unwrap_or("")
        .trim()
}
