// Source: xz-dev/openai-api-pi-extension efd65ed src/model-metadata.ts (parseChainEntry,
// expandChain) and src/metadata-config.ts (parseMetadataConfigValue), as AI-gateway
// services/routing/model-catalog reads its `metadata` block.
//! `metadata`: the catalog fallback's source chain and per-model rules, AI-gateway's block
//! with its names and shapes (owner decisions 2026-11-20).
//!
//! ```yaml
//! metadata:
//!   chain: ["@self", "models.dev/@creator/api_key", "modelparams.dev/@creator/api_key"]
//!   models:
//!     - match: "nim/**"
//!       chain: ["models.dev/nvidia/api_key", "@self"]
//!     - match: "**/gpt-image-*"
//!       overrides: {output_modalities: [image]}
//! ```
//!
//! - `chain` is the root chain. Absent means [`DEFAULT_CHAIN`]; `[]` turns the fallback off.
//! - `models` rules match the public model id with the `model-catalog` glob (`*` stays in one
//!   `/` segment, `**` crosses). Every matching rule applies in order: a rule's `chain`
//!   replaces the chain (`@default` inserts the root chain), and its `overrides` is an
//!   RFC 7396 patch over the listing fields.
//!
//! Not read: AI-gateway's `include_models` (it chooses which models are listed; membership
//! here comes only from the provider registry) and `sync_max_context_window` (cooker
//! listings have no `max_context_window` to keep in step).

use std::sync::Arc;

use serde_json::{Map, Value as Json};
use serde_yaml_ng::Value;

use super::Config;
use super::model_catalog::Glob;

/// The two bundled data sites.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Site {
    ModelsDev,
    Modelparams,
}

impl Site {
    pub fn as_str(self) -> &'static str {
        match self {
            Site::ModelsDev => "models.dev",
            Site::Modelparams => "modelparams.dev",
        }
    }
}

/// `AccessType`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Access {
    Subscription,
    ApiKey,
}

impl Access {
    pub fn as_str(self) -> &'static str {
        match self {
            Access::Subscription => "subscription",
            Access::ApiKey => "api_key",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "subscription" => Some(Access::Subscription),
            "api_key" => Some(Access::ApiKey),
            _ => None,
        }
    }
}

/// A configuration error with its field path (`MetadataConfigError`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChainError {
    pub path: String,
    pub message: String,
}

impl std::fmt::Display for ChainError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.path, self.message)
    }
}

impl std::error::Error for ChainError {}

pub fn chain_error(path: &str, message: impl Into<String>) -> ChainError {
    ChainError {
        path: path.to_owned(),
        message: message.into(),
    }
}

/// One parsed chain entry (`ExternalChainEntry` / `RecordChainEntry`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChainEntry {
    External {
        site: Site,
        /// A literal provider id, or `@creator`.
        provider: String,
        access: Access,
        /// A literal query id, or `@id`.
        model: String,
    },
    Record {
        keyword: String,
    },
}

/// The root chain when `metadata.chain` is absent: the registry row first, so the fallback
/// only fills what the provider registry leaves unknown (owner decision 2026-11-20; pi and
/// AI-gateway put `@self` last).
pub const DEFAULT_CHAIN: [&str; 3] = [
    "@self",
    "models.dev/@creator/api_key",
    "modelparams.dev/@creator/api_key",
];

/// The record sources (`DEFAULT_RECORD_SOURCES`): `@self` is the model's registry row.
pub const RECORD_SOURCES: [&str; 1] = ["@self"];

/// JSON string quoting as `JSON.stringify` writes it in error messages.
pub fn js_quote(s: &str) -> String {
    Json::String(s.to_owned()).to_string()
}

/// `parseChainEntry`: one entry; `@default` is expanded by the caller.
pub fn parse_chain_entry(token: &str, path: &str) -> Result<ChainEntry, ChainError> {
    if token.trim() != token || token.is_empty() {
        return Err(chain_error(path, "chain entries must be non-empty strings"));
    }
    if token == "@default" {
        return Err(chain_error(
            path,
            "@default is expanded before entry parsing and must not reach parseChainEntry",
        ));
    }
    if token.starts_with('@') {
        if RECORD_SOURCES.contains(&token) {
            return Ok(ChainEntry::Record {
                keyword: token.to_owned(),
            });
        }
        return Err(chain_error(
            path,
            format!("unknown record source; available: {}", RECORD_SOURCES.join(", ")),
        ));
    }
    // Split on the first three "/" only so a literal model id may contain "/".
    let mut parts = token.splitn(4, '/');
    let site = parts.next().unwrap_or("");
    let provider = parts.next().unwrap_or("");
    let access = parts.next().unwrap_or("");
    let model = parts.next().unwrap_or("@id");
    let site = match site {
        "models.dev" => Site::ModelsDev,
        "modelparams.dev" => Site::Modelparams,
        _ => {
            return Err(chain_error(
                path,
                "invalid site; available: models.dev, modelparams.dev",
            ));
        }
    };
    if provider.is_empty() || provider.contains('*') {
        return Err(chain_error(path, "invalid provider"));
    }
    let Some(access) = Access::parse(access) else {
        return Err(chain_error(path, "invalid access; available: subscription, api_key"));
    };
    if model != "@id" && (model.is_empty() || model.contains('*')) {
        return Err(chain_error(path, "invalid model id"));
    }
    Ok(ChainEntry::External {
        site,
        provider: provider.to_owned(),
        access,
        model: model.to_owned(),
    })
}

/// `expandChain`: `@default` becomes the root chain, then every token is parsed. An error
/// names the entry of `tokens` by its index, never by its text.
pub fn expand_chain(tokens: &[String], root: &[String], path: &str) -> Result<Vec<ChainEntry>, ChainError> {
    let mut out = Vec::new();
    for (i, token) in tokens.iter().enumerate() {
        let expanded = if token == "@default" {
            root
        } else {
            std::slice::from_ref(token)
        };
        for token in expanded {
            out.push(parse_chain_entry(token, &format!("{path}[{i}]"))?);
        }
    }
    Ok(out)
}

/// The listing fields an override may set, in pi's names. `max_input_tokens` supplies only
/// the `inputTokenLimit` of a Gemini row: an input limit is not the context window that the
/// other lists show, which `context_window` sets.
pub const OVERRIDE_FIELDS: [&str; 6] = [
    "context_window",
    "max_input_tokens",
    "max_output_tokens",
    "input_modalities",
    "output_modalities",
    "supported_reasoning_levels",
];

/// One `metadata.models` rule.
#[derive(Debug)]
pub struct MetadataRule {
    glob: Glob,
    /// Raw chain tokens; may contain `@default`.
    pub chain: Option<Vec<String>>,
    pub overrides: Option<Map<String, Json>>,
}

/// The `metadata` block of one config snapshot.
#[derive(Debug)]
pub struct Metadata {
    /// The root chain: `metadata.chain`, else [`DEFAULT_CHAIN`].
    pub chain: Vec<String>,
    pub rules: Vec<MetadataRule>,
}

impl Metadata {
    /// 0-based indexes of the rules whose glob matches `public_id`, in rule order.
    pub fn matching(&self, public_id: &str) -> Vec<usize> {
        let id: Vec<char> = public_id.chars().collect();
        (0..self.rules.len())
            .filter(|&i| self.rules[i].glob.matches(&id))
            .collect()
    }

    fn from_config(cfg: &Config) -> Self {
        let block = cfg.document.get("metadata");
        let strings = |v: Option<&Value>| -> Option<Vec<String>> {
            v?.as_sequence()
                .map(|s| s.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        };
        let chain = strings(block.and_then(|b| b.get("chain")))
            .unwrap_or_else(|| DEFAULT_CHAIN.iter().map(|s| (*s).to_owned()).collect());
        let rules = block
            .and_then(|b| b.get("models"))
            .and_then(Value::as_sequence)
            .into_iter()
            .flatten()
            .filter_map(|rule| {
                Some(MetadataRule {
                    glob: Glob::new(rule.get("match")?.as_str()?),
                    chain: strings(rule.get("chain")),
                    overrides: rule
                        .get("overrides")
                        .and_then(|o| serde_json::to_value(o).ok())
                        .and_then(|o| o.as_object().cloned()),
                })
            })
            .collect();
        Self { chain, rules }
    }
}

/// The config snapshot's parsed `metadata` block.
pub fn metadata(cfg: &Config) -> Arc<Metadata> {
    cfg.derived(Metadata::from_config)
}

fn chain_tokens(value: &Value, path: &str) -> Result<Vec<String>, ChainError> {
    let Some(items) = value.as_sequence() else {
        return Err(chain_error(path, "expected a list of chain entry strings"));
    };
    items
        .iter()
        .map(|item| {
            item.as_str()
                .map(str::to_owned)
                .ok_or_else(|| chain_error(path, "expected a list of chain entry strings"))
        })
        .collect()
}

fn check_override(key: &str, value: &Json, path: &str) -> Result<(), ChainError> {
    let ok = match key {
        _ if value.is_null() => true,
        "context_window" | "max_input_tokens" | "max_output_tokens" => value.as_u64().is_some_and(|n| n > 0),
        "input_modalities" | "output_modalities" => value
            .as_array()
            .is_some_and(|a| a.iter().all(|m| m.as_str().is_some_and(|s| !s.is_empty()))),
        "supported_reasoning_levels" => value
            .as_array()
            .is_some_and(|a| a.iter().all(|m| m.as_str().is_some_and(|s| !s.is_empty()))),
        _ => {
            return Err(chain_error(
                path,
                format!(
                    "overrides may not set {key}; supported fields: {} (max_input_tokens sets only Gemini's \
                     inputTokenLimit; use context_window for other models)",
                    OVERRIDE_FIELDS.join(", ")
                ),
            ));
        }
    };
    if ok {
        return Ok(());
    }
    let expected = if key.ends_with("_tokens") || key == "context_window" {
        "a positive integer or null"
    } else {
        "a list of non-empty strings or null"
    };
    Err(chain_error(path, format!("expected {expected}")))
}

/// `parseMetadataConfigValue`'s checks, with the field path. An explicit empty chain is
/// accepted (it turns the fallback off; pi rejects it).
fn check_block(block: &Value) -> Result<(), ChainError> {
    if !block.is_mapping() {
        return Err(chain_error("metadata", "expected a mapping"));
    }
    if let Some(chain) = block.get("chain") {
        for (i, token) in chain_tokens(chain, "metadata.chain")?.iter().enumerate() {
            let path = format!("metadata.chain[{i}]");
            if token == "@default" {
                return Err(chain_error(
                    &path,
                    "@default expands the root chain and is only allowed inside model rules",
                ));
            }
            parse_chain_entry(token, &path)?;
        }
    }
    let Some(rules) = block.get("models") else {
        return Ok(());
    };
    let Some(rules) = rules.as_sequence() else {
        return Err(chain_error(
            "metadata.models",
            "expected a list of `- match: <glob>` rules",
        ));
    };
    for (i, rule) in rules.iter().enumerate() {
        let path = format!("metadata.models[{i}]");
        if !rule.is_mapping() {
            return Err(chain_error(&path, "expected a mapping"));
        }
        if rule.get("match").and_then(Value::as_str).is_none_or(str::is_empty) {
            return Err(chain_error(
                &format!("{path}.match"),
                "expected a non-empty glob string",
            ));
        }
        if let Some(chain) = rule.get("chain") {
            let chain_path = format!("{path}.chain");
            for (i, token) in chain_tokens(chain, &chain_path)?.iter().enumerate() {
                if token != "@default" {
                    parse_chain_entry(token, &format!("{chain_path}[{i}]"))?;
                }
            }
        }
        if let Some(overrides) = rule.get("overrides") {
            let overrides_path = format!("{path}.overrides");
            let Some(map) = serde_json::to_value(overrides)
                .ok()
                .and_then(|o| o.as_object().cloned())
                .filter(|_| overrides.is_mapping())
            else {
                return Err(chain_error(&overrides_path, "expected a mapping"));
            };
            for (key, value) in &map {
                check_override(key, value, &format!("{overrides_path}.{key}"))?;
            }
        }
    }
    Ok(())
}

/// Rejects a `metadata` block [`Metadata`] would otherwise read loosely.
pub(super) fn check(doc: &Value) -> anyhow::Result<()> {
    match doc.get("metadata") {
        None | Some(Value::Null) => Ok(()),
        Some(block) => check_block(block).map_err(|e| anyhow::anyhow!("{e}")),
    }
}

#[cfg(test)]
#[path = "metadata_tests.rs"]
mod tests;
