//! Pinned static model catalog: `internal/registry/models/models.json` from CLIProxyAPI
//! v8.0.35, plus later upstream entries (such as GPT-6.3, Claude Fable 5.2 and Gemini 4)
//! and the 65536 output limit of Gemini 4 Argon.
//!
//! This is the static layer only. Go overlays a dynamic registry (per-credential
//! registrations, config model definitions, remote catalog refresh) and consults it before
//! these definitions (internal/registry/model_registry.go); that overlay belongs to the
//! server runtime.

use std::sync::LazyLock;

pub mod codex_client_models;
pub mod devin;
pub mod dynamic;

use serde::Deserialize;
use serde_json::{Map, Value};

mod model_json;
pub(crate) use model_json::go_integers;
pub use model_json::go_model_json;
use model_json::*;
mod load;
pub(crate) use load::claude_family_ids;
use load::*;
pub use load::{catalog_generation, pinned, refresh_catalog, validate_catalog_json};

/// The models.json built into the binary.
pub static MODELS_JSON: &str = include_str!("models.json");

/// Channels searched by [`Catalog::lookup`], in Go's `LookupStaticModelInfo` order
/// (internal/registry/model_definitions.go). `gemini-cli`, `codex-free`, `codex-team` and
/// `codex-plus` are not searched; Go reaches them only through per-channel getters.
/// After the `devin` section Go searches `staticDevinModels` ([`devin::static_models`]),
/// not the `devin_models.json` catalog.
const LOOKUP_ORDER: [&str; 10] = [
    "claude",
    "gemini",
    "vertex",
    "aistudio",
    "codex-pro",
    "kimi",
    "antigravity",
    "xai",
    "devin",
    "meta",
];

/// Thinking budget and level support (`ThinkingSupport` in model_registry.go), as the
/// model catalogs spell it (`zero_allowed`). Config YAML spells its fields in kebab case
/// and decodes through [`dynamic::ConfigModel`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct ThinkingSupport {
    pub min: i64,
    pub max: i64,
    pub zero_allowed: bool,
    pub dynamic_allowed: bool,
    /// The Claude `thinking.type` that turns thinking off. Empty means `disabled`;
    /// claude-sonnet-5-5 needs `between_tools`.
    pub disable_type: String,
    /// Discrete effort levels; empty means budget-based thinking.
    pub levels: Vec<String>,
}

/// One model definition. Typed fields cover what routing and translation read; `raw` keeps
/// the full published object in file key order for handlers that render Go's shapes.
#[derive(Debug, Clone)]
pub struct ModelInfo {
    pub id: String,
    /// Go's `type` field: the provider family that serves the model.
    pub kind: String,
    pub thinking: Option<ThinkingSupport>,
    pub raw: Map<String, Value>,
}

impl ModelInfo {
    /// Whether the resolved model is a config entry marked `is-compat` (Go
    /// `ModelInfo.IsCompat`). Only registry-resolved models carry it.
    pub fn is_compat(&self) -> bool {
        self.raw.get("is_compat").and_then(Value::as_bool).unwrap_or(false)
    }

    pub fn from_raw(raw: Map<String, Value>) -> Result<Self, serde_json::Error> {
        #[derive(Deserialize)]
        struct Typed {
            id: String,
            #[serde(default, rename = "type")]
            kind: String,
            #[serde(default)]
            thinking: Option<ThinkingSupport>,
        }
        let typed: Typed = serde_json::from_value(Value::Object(go_integers(&raw)))?;
        Ok(Self {
            id: typed.id,
            kind: typed.kind,
            thinking: typed.thinking,
            raw,
        })
    }
}

pub struct Catalog {
    /// Channels in file order.
    channels: Vec<(String, Vec<ModelInfo>)>,
}

impl Catalog {
    pub fn parse(json: &str) -> Result<Self, serde_json::Error> {
        Self::from_root(serde_json::from_str(json)?)
    }

    fn from_root(root: Map<String, Value>) -> Result<Self, serde_json::Error> {
        let mut channels = Vec::with_capacity(root.len());
        for (name, models) in root {
            if models.is_null() {
                continue;
            }
            let models: Vec<Map<String, Value>> = serde_json::from_value(models)?;
            let models = models.into_iter().map(ModelInfo::from_raw).collect::<Result<_, _>>()?;
            channels.push((name, models));
        }
        Ok(Self { channels })
    }

    /// Definitions for one channel (`claude`, `codex-plus`, ...), empty when unknown.
    pub fn channel(&self, name: &str) -> &[ModelInfo] {
        self.channels
            .iter()
            .find(|(n, _)| n == name)
            .map_or(&[], |(_, models)| models.as_slice())
    }

    /// First definition with this exact ID across channels, in Go's search order. The same
    /// ID can mean different things per channel (`claude-sonnet-4-6` is also an
    /// Antigravity model), so callers that know the provider should use [`Self::channel`].
    pub fn lookup(&self, id: &str) -> Option<&ModelInfo> {
        if id.is_empty() {
            return None;
        }
        LOOKUP_ORDER
            .iter()
            .flat_map(|channel| {
                let statics: &[ModelInfo] = if *channel == "devin" {
                    devin::static_models()
                } else {
                    &[]
                };
                self.channel(channel).iter().chain(statics)
            })
            .find(|m| m.id == id)
            .or_else(|| {
                let claude = self.channel("claude");
                claude_family_ids(id)
                    .into_iter()
                    .find_map(|family| claude.iter().find(|m| m.id == family))
            })
    }
}

use Kind::*;

/// The server's dynamic registry, consulted before the pinned catalog.
pub trait Overlay: Send + Sync {
    /// A registered model by public ID, preferring `provider`'s registration.
    fn lookup(&self, id: &str, provider: Option<&str>) -> Option<ModelInfo>;
    /// The model one credential registered under `model` (config model entries carry
    /// display names, context limits, thinking and `is_compat`).
    fn for_credential(&self, credential_id: &str, model: &str) -> Option<ModelInfo>;
    /// Go `GetAvailableModelsByProvider`: the models `provider`'s credentials currently
    /// serve (translators read Antigravity's `supports_web_search` from them). Defaults
    /// to none.
    fn available_by_provider(&self, _provider: &str) -> Vec<ModelInfo> {
        Vec::new()
    }
    /// Go `GetAvailableModels("openai")`: every model some credential can serve now, in
    /// registry order (Codex `spawn_agent` descriptions list them). Defaults to none.
    fn available(&self) -> Vec<ModelInfo> {
        Vec::new()
    }
    /// Go `GetModelProviders`: the providers that registered exactly `model`, most
    /// registrations first. Defaults to none.
    fn model_providers(&self, _model: &str) -> Vec<String> {
        Vec::new()
    }
}

static OVERLAY: std::sync::RwLock<Option<std::sync::Arc<dyn Overlay>>> = std::sync::RwLock::new(None);

/// Installs (or removes) the dynamic registry. The server installs its own once at startup.
pub fn install_overlay(overlay: Option<std::sync::Arc<dyn Overlay>>) {
    *OVERLAY.write().unwrap_or_else(std::sync::PoisonError::into_inner) = overlay;
}

fn overlay() -> Option<std::sync::Arc<dyn Overlay>> {
    OVERLAY
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Go `registry.LookupModelInfo`: registered models first, then the pinned catalog.
pub fn lookup_model(id: &str, provider: Option<&str>) -> Option<ModelInfo> {
    let id = id.trim();
    if id.is_empty() {
        return None;
    }
    registered_model(id, provider)
        .map(with_catalog_facts)
        .or_else(|| pinned().lookup(id).cloned())
}

/// The model as `provider`'s accounts registered it, or as any account did without a
/// `provider`. Unlike Go's `GetModelInfo`, another provider's registration never answers for
/// `provider`: Antigravity's `claude-sonnet-4-6` has other thinking limits than Claude's.
pub fn registered_model(id: &str, provider: Option<&str>) -> Option<ModelInfo> {
    let overlay = overlay()?;
    if let Some(provider) = provider
        && !overlay.model_providers(id).iter().any(|p| p == provider)
    {
        return None;
    }
    overlay.lookup(id, provider)
}

/// A configured `models` entry carries no limits, and its thinking is unchecked unless it
/// declares its own; the catalog's definition of the same model supplies both.
fn with_catalog_facts(registered: ModelInfo) -> ModelInfo {
    let is = |key: &str| registered.raw.get(key) == Some(&Value::Bool(true));
    if !is("user_defined") || is("explicit_thinking") {
        return registered;
    }
    let Some(mut info) = pinned().lookup(&registered.id).cloned() else {
        return registered;
    };
    // The account decides this one: a Codex API key does not take configuration updates.
    let updates = is("support_configuration_update");
    info.raw.insert("support_configuration_update".into(), updates.into());
    info
}

/// Go `GetGlobalRegistry().GetAvailableModelsByProvider(provider)`; empty without an
/// installed registry.
pub fn available_models_by_provider(provider: &str) -> Vec<ModelInfo> {
    overlay().map(|o| o.available_by_provider(provider)).unwrap_or_default()
}

/// Go `GetGlobalRegistry().GetAvailableModels("openai")`; empty without an installed
/// registry.
pub fn available_models() -> Vec<ModelInfo> {
    overlay().map(|o| o.available()).unwrap_or_default()
}

/// The model info resolved for one credential and model (Go attaches this to the
/// execution request), when the registry is installed and the credential registered it.
pub fn credential_model(credential_id: &str, model: &str) -> Option<ModelInfo> {
    overlay().and_then(|o| o.for_credential(credential_id, model))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog(json: &str) -> Catalog {
        Catalog::parse(json).unwrap()
    }

    /// Go TestLookupStaticModelInfoClaudeVariantsUseCatalogEntry (claude_family_lookup_test.go).
    #[test]
    fn claude_variants_use_their_catalog_entry() {
        let c = catalog(MODELS_JSON);
        for (id, family) in [
            ("claude-opus-5-5[1m]", "claude-opus-5-5"),
            ("claude-opus-5-5-20261001", "claude-opus-5-5"),
            ("claude-opus-5-5-20261001[1m]", "claude-opus-5-5"),
            ("claude-sonnet-5-5[1m]", "claude-sonnet-5-5"),
            ("claude-sonnet-5-5-20261001", "claude-sonnet-5-5"),
            ("claude-fable-5[1m]", "claude-fable-5"),
            ("claude-fable-5-1[1m]", "claude-fable-5-1"),
            ("claude-haiku-4-5-20251001[1m]", "claude-haiku-4-5-20251001"),
        ] {
            assert_eq!(c.lookup(id).map(|m| m.id.as_str()), Some(family), "{id}");
        }
        assert_eq!(
            c.lookup("claude-haiku-4-5-20251001").map(|m| m.id.as_str()),
            Some("claude-haiku-4-5-20251001")
        );
        for id in [
            "claude-unknown-20261001",
            "claude-opus-5-5-2026",
            "claude-opus-5-5[1m",
            "gpt-5[1m]",
        ] {
            assert!(c.lookup(id).is_none(), "{id}");
        }
        assert_eq!(
            c.lookup("claude-sonnet-5-5")
                .and_then(|m| m.thinking.as_ref())
                .map(|t| t.disable_type.as_str()),
            Some("between_tools")
        );
    }

    /// Go TestDetectChangedProviders_CodexConfigurationUpdate: an internal-field-only
    /// change in a Codex tier reports `codex`.
    #[test]
    fn detect_changed_providers_codex_configuration_update() {
        let old = catalog(r#"{"codex-free":[{"id":"gpt-6-luna"}]}"#);
        let new = catalog(r#"{"codex-free":[{"id":"gpt-6-luna","support_configuration_update":true}]}"#);
        assert_eq!(changed_providers(&old, &new), ["codex"]);
    }

    /// Go TestDetectChangedProviders_KimiAliases: a Kimi change reports every Kimi alias.
    #[test]
    fn detect_changed_providers_kimi_aliases() {
        let old = catalog(r#"{"kimi":[{"id":"kimi-k2"}]}"#);
        let new = catalog(r#"{"kimi":[{"id":"kimi-k2"},{"id":"kimi-k3"}]}"#);
        assert_eq!(
            changed_providers(&old, &new),
            ["kimi", "kimi-ai", "kimi.ai", "kimi.com"]
        );
        // Gemini changes cover both Gemini protocols; unchanged sections report nothing.
        let old = catalog(r#"{"gemini":[{"id":"g"}],"claude":[{"id":"c"}]}"#);
        let new = catalog(r#"{"gemini":[{"id":"g","display_name":"G"}],"claude":[{"id":"c"}]}"#);
        assert_eq!(changed_providers(&old, &new), ["gemini", "gemini-interactions"]);
    }

    /// Go validateModelsCatalog: null entries, empty ids and duplicates in required
    /// sections reject the catalog; empty sections and unvalidated ones do not.
    #[test]
    fn validate_catalog_follows_go() {
        let check = |json: &str| validate_catalog(&serde_json::from_str(json).unwrap());
        assert!(check(r#"{"claude":[]}"#).is_ok());
        assert!(check(r#"{"gemini-cli":[{"id":"x"},{"id":"x"}]}"#).is_ok());
        assert_eq!(check(r#"{"claude":[null]}"#).unwrap_err(), "claude[0] is null");
        assert_eq!(
            check(r#"{"xai":[{"id":"a"},{"id":" "}]}"#).unwrap_err(),
            "xai[1] has empty id"
        );
        assert_eq!(
            check(r#"{"meta":[{"id":"m"},{"id":" m "}]}"#).unwrap_err(),
            "meta contains duplicate model id \"m\""
        );
    }

    /// Go 1.26.4 `json.Unmarshal` into `registry.ModelInfo`, then `json.Marshal`
    /// (recorded from the v8.0.35 reference); `None` where Go's decode fails.
    #[test]
    fn models_decode_like_go_model_info() {
        let cases: [(&str, Option<&str>); 11] = [
            (
                r#"{"id":"gemini-typed","InputTokenLimit":123,"supportedInputModalities":[null,"text"],"config":{"override_header":{"X-Test":null,"b":"<v>"}},"THINKING":{"Min":1,"levels":[null],"DISABLE_TYPE":"x"},"Display_Name":"D","created":-0,"native_capabilities":{"web_search":true},"unknown":{"a":[1.5]}}"#,
                Some(
                    r#"{"id":"gemini-typed","object":"","created":0,"owned_by":"","type":"","display_name":"D","inputTokenLimit":123,"supportedInputModalities":["","text"],"thinking":{"min":1,"disable_type":"x","levels":[""]},"config":{"override_header":{"X-Test":"","b":"<v>"}}}"#,
                ),
            ),
            (
                r#"{"id":"n","display_name":null,"thinking":null,"config":{},"supportedOutputModalities":[],"supports_web_search":true}"#,
                Some(
                    r#"{"id":"n","object":"","created":0,"owned_by":"","type":"","supports_web_search":true,"config":{}}"#,
                ),
            ),
            (r#"{"id":"bad","inputTokenLimit":1.5}"#, None),
            (r#"{"id":"bad","inputTokenLimit":1e2}"#, None),
            (r#"{"id":"bad","inputTokenLimit":"5"}"#, None),
            (r#"{"id":"bad","created":9223372036854775808}"#, None),
            (r#"{"id":"bad","supportedInputModalities":[1]}"#, None),
            (r#"{"id":"bad","config":{"override_header":{"a":1}}}"#, None),
            (r#"{"id":"bad","native_capabilities":{"web_search":"yes"}}"#, None),
            (r#"{"id":"bad","support_configuration_update":1}"#, None),
            (r#"{"id":"bad","thinking":[]}"#, None),
        ];
        for (input, want) in cases {
            let got = go_model_json(&serde_json::from_str(input).unwrap()).ok();
            // Go escapes `<` and `>`; the management writer does too, serde does not.
            let want: Option<Value> = want.map(|w| serde_json::from_str(w).unwrap());
            assert_eq!(
                got.as_ref().map(Value::to_string),
                want.as_ref().map(Value::to_string),
                "{input}"
            );
        }
        // The embedded catalog decodes as Go's does.
        decode_catalog(&serde_json::from_str(MODELS_JSON).unwrap()).unwrap();
        check_catalog_members(MODELS_JSON).unwrap();
    }

    #[test]
    fn embedded_catalog_matches_go_channel_sizes() {
        let catalog = pinned();
        let sizes: Vec<(&str, usize)> = catalog.channels.iter().map(|(n, m)| (n.as_str(), m.len())).collect();
        assert_eq!(
            sizes,
            [
                ("claude", 22),
                ("gemini", 16),
                ("vertex", 26),
                ("gemini-cli", 7),
                ("aistudio", 20),
                ("codex-free", 6),
                ("codex-team", 14),
                ("codex-plus", 14),
                ("codex-pro", 14),
                ("kimi", 12),
                ("antigravity", 15),
                ("xai", 15),
                ("meta", 11),
            ]
        );
    }

    #[test]
    fn lookup_follows_go_search_order_across_providers() {
        let catalog = pinned();
        // Present in claude and antigravity: the claude definition wins.
        assert_eq!(catalog.lookup("claude-sonnet-4-6").unwrap().kind, "claude");
        // Only in vertex and antigravity: vertex is searched first.
        assert_eq!(catalog.lookup("gemini-3-flash").unwrap().kind, "gemini");
        // Non-Claude capabilities are visible to Claude-bound translation (Go does the same).
        let kimi = catalog.lookup("kimi-k2.5").unwrap().thinking.as_ref().unwrap();
        assert_eq!(kimi.levels, ["low", "high"]);
        assert!(kimi.zero_allowed);
        assert!(catalog.lookup("").is_none());
        assert!(catalog.lookup("no-such-model").is_none());
    }

    #[test]
    fn raw_definition_keeps_published_key_order() {
        let haiku = &pinned().channel("claude")[0];
        let keys: Vec<&str> = haiku.raw.keys().map(String::as_str).collect();
        assert_eq!(&keys[..4], ["id", "object", "created", "owned_by"]);
        assert_eq!(haiku.thinking.as_ref().unwrap().min, 1024);
    }

    #[test]
    fn later_upstream_models_state_their_limits() {
        let c = catalog(MODELS_JSON);
        for channel in ["codex-team", "codex-plus", "codex-pro"] {
            for (id, context) in [("gpt-6.2-astra", 272_000), ("gpt-6.2-sol", 500_000)] {
                let m = c.channel(channel).iter().find(|m| m.id == id).unwrap();
                assert_eq!(m.raw["context_length"], context, "{channel} {id}");
                assert_eq!(m.raw["max_completion_tokens"], 128_000, "{channel} {id}");
            }
        }
        for id in ["claude-opus-5-6", "claude-sonnet-5-6"] {
            let m = c.lookup(id).unwrap();
            assert_eq!(m.raw["context_length"], 1_000_000, "{id}");
            assert_eq!(m.raw["max_completion_tokens"], 128_000, "{id}");
        }
        for (channel, id) in [
            ("gemini", "gemini-4-argon"),
            ("vertex", "gemini-4-argon"),
            ("antigravity", "gemini-4-argon-high"),
        ] {
            let m = c.channel(channel).iter().find(|m| m.id == id).unwrap();
            assert_eq!(m.raw["max_completion_tokens"], 65_536, "{channel} {id}");
        }
        let codex = codex_client_models::CLIENT_MODELS_JSON;
        codex_client_models::validate(codex.as_bytes()).unwrap();
        assert_eq!(
            codex,
            crate::wire_codex_client::CLIENT_MODELS_JSON,
            "the two copies differ"
        );
        for slug in ["gpt-6.3-astra", "gpt-6.2-astra", "gpt-6.2-sol", "gpt-6.1-terra"] {
            assert!(codex.contains(&format!(r#""slug": "{slug}""#)), "{slug}");
        }
    }
}
