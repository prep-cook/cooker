//! The models of one credential and its web search hints.

use super::*;

/// Go `asyncProbeAntigravityCapabilities`: the upstream model IDs (lowercased) that each
/// Antigravity credential's capability probe reported in `webSearchModelIds`, written by
/// the Antigravity executor ([`set_web_search_hints`]). [`models_for`] marks those
/// models, and so their aliases and prefixed copies, `supports_web_search`.
static WEB_SEARCH_HINTS: std::sync::LazyLock<std::sync::RwLock<HashMap<String, std::collections::HashSet<String>>>> =
    std::sync::LazyLock::new(Default::default);

static HINTS_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Replaces the web-search hints of one credential (empty clears them) and reports
/// whether they changed; a change bumps [`capabilities_generation`].
pub fn set_web_search_hints(credential: &str, ids: std::collections::HashSet<String>) -> bool {
    let mut hints = WEB_SEARCH_HINTS
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let changed = if ids.is_empty() {
        hints.remove(credential).is_some()
    } else if hints.get(credential) == Some(&ids) {
        false
    } else {
        hints.insert(credential.to_owned(), ids);
        true
    };
    if changed {
        HINTS_GENERATION.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }
    changed
}

/// Bumped whenever [`set_web_search_hints`] changes a credential's hints; registries
/// derived from credentials key on it.
pub fn capabilities_generation() -> u64 {
    HINTS_GENERATION.load(std::sync::atomic::Ordering::Acquire)
}

/// `applyAntigravityFetchedModelCapabilities` with the credential's probe result.
fn with_web_search_hints(credential: &str, mut models: Vec<Spec>) -> Vec<Spec> {
    let hints = WEB_SEARCH_HINTS
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(ids) = hints.get(credential) {
        for model in &mut models {
            if ids.contains(&model.id.trim().go_lower()) {
                model.supports_web_search = true;
            }
        }
    }
    models
}

/// The models one credential registers (Go `registerModelsForAuth`), or none.
pub fn models_for(cfg: &Config, aliases: &HashMap<String, Vec<OAuthAlias>>, c: &Credential, now: i64) -> Vec<Spec> {
    account_models(cfg, aliases, c, now, &crate::copilot::Catalogs::default())
}

/// Apply account capabilities before exclusions, aliases and prefixes.
pub fn account_models(
    cfg: &Config,
    aliases: &HashMap<String, Vec<OAuthAlias>>,
    c: &Credential,
    now: i64,
    catalogs: &crate::copilot::Catalogs,
) -> Vec<Spec> {
    register(cfg, aliases, c, now, catalogs, &excluded_for(cfg, c))
}

/// Each public name in registration order and whether exclusions remove it.
/// Compare after aliasing and prefixing: an exclusion matches the source, not its copies.
pub fn account_model_listing(
    cfg: &Config,
    aliases: &HashMap<String, Vec<OAuthAlias>>,
    c: &Credential,
    now: i64,
    catalogs: &crate::copilot::Catalogs,
) -> impl Iterator<Item = (Spec, bool)> {
    let excluded = excluded_for(cfg, c);
    let served = (!excluded.is_empty()).then(|| {
        register(cfg, aliases, c, now, catalogs, &excluded)
            .into_iter()
            .map(|m| m.id)
            .collect::<std::collections::HashSet<_>>()
    });
    register(cfg, aliases, c, now, catalogs, &[])
        .into_iter()
        .map(move |model| {
            let excluded = served.as_ref().is_some_and(|ids| !ids.contains(&model.id));
            (model, excluded)
        })
}

fn register(
    cfg: &Config,
    aliases: &HashMap<String, Vec<OAuthAlias>>,
    c: &Credential,
    now: i64,
    catalogs: &crate::copilot::Catalogs,
    excluded: &[String],
) -> Vec<Spec> {
    if c.disabled {
        return Vec::new();
    }
    let configured = config_models(c);
    let api_key = is_api_key(c);
    let provider = c.provider.trim().go_lower();
    if openai_compat(c) {
        let owned_by = c.attributes.get("compat_name").cloned().unwrap_or_default();
        let models = compat_models(&configured, &owned_by, now);
        return apply_prefix(models, credential_prefix(c), cfg.routing.force_model_prefix);
    }
    let with_config = |channel_models: Vec<Spec>, owned_by: &str, kind: &str, metadata: &str| {
        if configured.is_empty() {
            channel_models
        } else {
            build_config_models(&configured, owned_by, kind, metadata, now)
        }
    };
    let mut models = match provider.as_str() {
        "gemini" | "gemini-interactions" => with_config(channel("gemini"), "google", "gemini", "gemini"),
        "vertex" if matches!(c.source, Source::Config { .. }) => {
            with_config(channel("vertex"), "google", "vertex", "vertex")
        }
        "vertex" => vertex_service_account_models(aliases, c, channel("vertex"), now),
        "aistudio" => channel("aistudio"),
        "antigravity" => with_web_search_hints(&c.id, channel("antigravity")),
        "claude" => with_config(channel("claude"), "anthropic", "claude", "claude"),
        "codex" if api_key => {
            if configured.is_empty() {
                let mut models = codex_channel("codex-pro");
                for m in &mut models {
                    m.support_configuration_update = false;
                }
                models
            } else {
                build_config_models(&configured, "openai", "openai", "codex", now)
            }
        }
        "codex" => codex_sign_in(c),
        "kimi" | "kimi-ai" | "kimi.ai" | "kimi.com" => channel("kimi"),
        "xai" => with_config(static_channel("xai"), "xai", "xai", "xai"),
        "meta" => with_config(channel("meta"), "meta", "meta", "meta"),
        // Some presets need the account to name an endpoint before they can be offered.
        "copilot" => catalogs.get(c).unwrap_or_else(|| {
            let mut models = channel("copilot");
            models.retain(|m| !m.supported_endpoints.is_empty());
            models
        }),
        // Go `registry.GetDevinModels()`: the live Devin catalog, never config models.
        "devin" => static_channel("devin"),
        _ => Vec::new(),
    };
    if provider == "vertex" {
        set_vertex_methods(c, &mut models);
    }
    let models = apply_excluded(models, excluded);
    let models = apply_aliases(&oauth_aliases_for(aliases, c), models);
    apply_prefix(models, credential_prefix(c), cfg.routing.force_model_prefix)
}

fn set_vertex_methods(c: &Credential, models: &mut [Spec]) {
    for model in models {
        let target = if model.metadata_model_id.is_empty() {
            &model.id
        } else {
            &model.metadata_model_id
        };
        if !crate::vertex_exec::VertexCapability::for_model(c, target).supports_count_tokens() {
            model
                .supported_generation_methods
                .retain(|method| method != "countTokens");
        }
    }
}

/// The model names an auth file lists (Go d9451cb6): a comma-separated string, an
/// array of strings, or an array of entries with a string `name`.
pub fn for_each_model_name(raw: &Value, mut f: impl FnMut(&str)) {
    match raw {
        Value::String(s) => s.split(',').for_each(f),
        Value::Array(items) => {
            for item in items {
                match item {
                    Value::String(s) => f(s),
                    Value::Object(entry) => {
                        if let Some(name) = entry.get("name").and_then(Value::as_str) {
                            f(name);
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

/// Go `appendVertexServiceAccountModels` (d9451cb6): a Vertex file's catalog plus the
/// partner and open models it names (the `openapi_models` attribute, the file's
/// `openapi_models` and `models`) and the OAuth alias targets, each new one as a
/// user-defined Vertex model owned by its publisher.
fn vertex_service_account_models(
    aliases: &HashMap<String, Vec<OAuthAlias>>,
    c: &Credential,
    mut models: Vec<Spec>,
    now: i64,
) -> Vec<Spec> {
    let mut seen: std::collections::HashSet<String> = models.iter().map(|m| m.id.trim().go_lower()).collect();
    let mut extra = Vec::new();
    let mut add = |raw: &str| {
        let name = raw.trim();
        if !name.is_empty() && seen.insert(name.go_lower()) {
            extra.push(name.to_owned());
        }
    };
    if let Some(raw) = c.attributes.get("openapi_models") {
        raw.split(',').for_each(&mut add);
    }
    for key in ["openapi_models", "openapi-models", "models"] {
        if let Some(raw) = c.metadata.get(key) {
            for_each_model_name(raw, &mut add);
        }
    }
    for entry in oauth_aliases_for(aliases, c) {
        add(&entry.name);
    }
    models.extend(extra.into_iter().map(|name| {
        let owned_by = name
            .split_once('/')
            .map(|(publisher, _)| publisher.trim())
            .filter(|p| !p.is_empty())
            .unwrap_or("google")
            .to_owned();
        // `modelconfig.ResolveModelInfo`: the catalog's thinking for the base name.
        let thinking = pinned()
            .lookup(canonical_model(&name))
            .and_then(|i| i.thinking.clone())
            .or_else(|| {
                Some(ThinkingSupport {
                    levels: vec!["low".into(), "medium".into(), "high".into()],
                    ..ThinkingSupport::default()
                })
            });
        Spec {
            id: name.clone(),
            metadata_model_id: name.clone(),
            object: "model".into(),
            created: now,
            owned_by,
            kind: "vertex".into(),
            display_name: name,
            thinking,
            user_defined: true,
            ..Spec::default()
        }
    }));
    models
}
