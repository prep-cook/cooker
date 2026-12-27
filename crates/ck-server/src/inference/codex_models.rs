//! `GET /v1/models?client_version=…`: the catalog official Codex clients load
//! (OpenAIAPIHandler.OpenAIModels with `client_version`, sdk/api/handlers/openai/
//! codex_client_models.go), built by `ck_model_catalog::codex_catalog` from the models this
//! proxy serves now.

use std::collections::BTreeMap;

use ck_config::Config;
use ck_model_catalog::codex_catalog::{self, ModelFacts};
use ck_provider::json::GoValue;
use ck_provider::registry::ModelInfo;

use super::models::Catalog;
use crate::Runtime;
use ck_provider::registry::dynamic::{self, Registry, Spec};

/// Providers whose Go executor implements `SupportsApplyPatch` (AI Studio and Gemini CLI
/// do not).
const APPLY_PATCH_PROVIDERS: [&str; 11] = [
    "codex",
    "claude",
    "gemini",
    "vertex",
    "antigravity",
    "openai-compatibility",
    "kimi",
    "meta",
    "devin",
    "xai",
    "copilot",
];

fn flag(cfg: &Config, path: &[&str]) -> bool {
    path.iter()
        .try_fold(&cfg.document, |v, k| v.get(*k))
        .and_then(serde_yaml_ng::Value::as_bool)
        .unwrap_or(false)
}

/// The catalog as sent, or with `detail` the entry with that slug; `None` when there is none.
pub(super) fn body(rt: &Runtime, catalog: &Catalog, client_version: &str, detail: Option<&str>) -> Option<String> {
    let cfg = &catalog.config;
    let registry = &catalog.registry;
    let models: Vec<_> = catalog.available(rt).collect();
    let available: Vec<_> = models.iter().map(|model| openai_map(model)).collect();
    let facts = Facts(registry);
    let apply_patch = |model: &str| {
        let providers = registry.providers(model);
        !providers.is_empty()
            && providers.iter().all(|p| {
                rt.executors.supports(p)
                    && (APPLY_PATCH_PROVIDERS.contains(&p.as_str()) || ck_provider::openai_compat::handles(p))
            })
    };
    let capability: Option<&dyn Fn(&str) -> bool> = if flag(cfg, &["client", "codex", "enable-apply-patch"]) {
        Some(&apply_patch)
    } else {
        None
    };
    // Go `SupportsNativeToolSearchForModel`, consulted while upstream.claude.tool-search
    // is on: every enabled credential serving the model (else its unprefixed ID) is a
    // Claude credential with native tool search for its execution model.
    let native = flag(cfg, &["upstream", "claude", "tool-search"]).then(|| {
        (
            &catalog.credentials,
            dynamic::global_aliases(cfg),
            ck_provider::claude::native_tool_search(cfg),
        )
    });
    let native_search = |model: &str| {
        let Some((credentials, aliases, claude_native)) = &native else {
            return false;
        };
        let serving = |model: &str| -> Vec<&ck_provider::credential::Credential> {
            credentials
                .iter()
                .filter(|c| !model.is_empty() && !c.disabled && registry.client_supports(&c.id, model))
                .map(|c| &**c)
                .collect()
        };
        let mut model = model.trim();
        let mut found = serving(model);
        if found.is_empty()
            && let Some((_, base)) = model.split_once('/')
        {
            model = base.trim();
            found = serving(model);
        }
        !found.is_empty()
            && found.iter().all(|c| {
                c.provider == "claude" && rt.executors.supports(&c.provider) && {
                    let (models, _) = dynamic::execution_models(aliases, c, model);
                    let upstream = models.first().map(|m| m.trim()).filter(|m| !m.is_empty());
                    claude_native(c, upstream.unwrap_or(model))
                }
            })
    };
    let tool_search: Option<&dyn Fn(&str) -> bool> = if native.is_some() { Some(&native_search) } else { None };
    let body = codex_catalog::build_response(
        &available,
        &facts,
        capability,
        tool_search,
        ck_provider::wire_codex_client::Settings::from_config(cfg).optimize_multi_agent_v2,
        client_version,
        &codex_catalog::metadata(cfg, &models),
    );
    let shown = match detail {
        None => body,
        Some(slug) => with_slug(body, slug)?,
    };
    Some(String::from_utf8_lossy(&codex_catalog::marshal_compact(&shown)).into_owned())
}

/// The entry of `{"models": [...]}` whose slug is `slug`.
fn with_slug(catalog: GoValue, slug: &str) -> Option<GoValue> {
    let models = catalog.into_object().ok()?.remove("models")?.into_array().ok()?;
    models.into_iter().find(|model| {
        matches!(model, GoValue::Object(entry)
            if matches!(entry.get("slug"), Some(GoValue::String(found)) if found == slug))
    })
}

/// `convertModelToMap(model, "openai")`.
fn openai_map(m: &Spec) -> BTreeMap<String, GoValue> {
    let mut out = BTreeMap::new();
    let mut text = |k: &str, v: &str, always: bool| {
        if always || !v.is_empty() {
            out.insert(k.to_owned(), GoValue::String(v.to_owned()));
        }
    };
    text("id", &m.id, true);
    text("object", "model", true);
    text("owned_by", &m.owned_by, true);
    text("type", &m.kind, false);
    text("display_name", &m.display_name, false);
    text("version", &m.version, false);
    text("description", &m.description, false);
    for (key, value) in [
        ("created", m.created),
        ("context_length", m.context_length),
        ("max_context_length", m.max_context_length),
        ("max_completion_tokens", m.max_completion_tokens),
        ("inputTokenLimit", m.input_token_limit),
        ("outputTokenLimit", m.output_token_limit),
    ] {
        if value > 0 {
            out.insert(key.to_owned(), GoValue::Number(value.to_string()));
        }
    }
    if !m.supported_parameters.is_empty() {
        out.insert(
            "supported_parameters".to_owned(),
            GoValue::Array(
                m.supported_parameters
                    .iter()
                    .map(|p| GoValue::String(p.clone()))
                    .collect(),
            ),
        );
    }
    out
}

struct Facts<'a>(&'a Registry);

fn from_spec(s: &Spec) -> ModelFacts {
    ModelFacts {
        id: s.id.clone(),
        kind: s.kind.clone(),
        owned_by: s.owned_by.clone(),
        display_name: s.display_name.clone(),
        description: s.description.clone(),
        context_length: s.context_length,
        metadata_model_id: s.metadata_model_id.clone(),
        thinking: s.thinking.clone(),
        explicit_thinking: s.explicit_thinking,
        input_modalities: s.supported_input_modalities.clone(),
        explicit_input_modalities: s.explicit_input_modalities,
    }
}

fn from_static(info: &ModelInfo) -> ModelFacts {
    let text = |k: &str| {
        info.raw
            .get(k)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    ModelFacts {
        id: info.id.clone(),
        kind: info.kind.clone(),
        owned_by: text("owned_by"),
        display_name: text("display_name"),
        description: text("description"),
        context_length: info
            .raw
            .get("context_length")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or_default(),
        thinking: info.thinking.clone(),
        input_modalities: info
            .raw
            .get("supportedInputModalities")
            .and_then(serde_json::Value::as_array)
            .map(|a| a.iter().filter_map(|m| m.as_str().map(str::to_owned)).collect())
            .unwrap_or_default(),
        ..ModelFacts::default()
    }
}

impl codex_catalog::Registry for Facts<'_> {
    /// Go `LookupModelInfo`: registered models, then the static catalog.
    fn lookup(&self, id: &str, provider: Option<&str>) -> Option<ModelFacts> {
        let id = id.trim();
        if id.is_empty() {
            return None;
        }
        self.0
            .info(id, provider)
            .map(|s| from_spec(&s))
            .or_else(|| ck_provider::registry::pinned().lookup(id).map(from_static))
    }

    fn providers(&self, id: &str) -> Vec<String> {
        self.0.providers(id)
    }

    fn web_search(&self, id: &str) -> Option<bool> {
        self.0.responses_web_search(id)
    }
}
