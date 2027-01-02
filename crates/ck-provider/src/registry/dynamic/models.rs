//! The models of one credential and its capabilities.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, PoisonError, RwLock};

use super::*;
use crate::credential::AccountId;
use crate::model_probes::key_lists::Directory;

/// Names that qualify built-ins, and provider rows that can also introduce new models.
#[derive(Debug, Default, PartialEq)]
pub struct ProbedModels {
    pub provider: &'static str,
    pub listed: Vec<Spec>,
    pub available: HashSet<String>,
    pub aliases: HashMap<String, String>,
    pub web_search: HashSet<String>,
}

type AccountModels = (AccountId, Arc<ProbedModels>);

static PROBED_MODELS: LazyLock<RwLock<HashMap<String, AccountModels>>> = LazyLock::new(Default::default);
static CAPABILITIES_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Publish availability and search support together so a registry never mixes two probe answers.
pub fn set_probed_models(credential: &str, answer: Option<AccountModels>) -> bool {
    let mut models = PROBED_MODELS.write().unwrap_or_else(PoisonError::into_inner);
    let changed = match answer {
        Some((account, answer)) => {
            let changed = !models
                .get(credential)
                .is_some_and(|(current, models)| current.same(&account) && *models == answer);
            models.insert(credential.to_owned(), (account, answer));
            changed
        }
        None => models.remove(credential).is_some(),
    };
    if changed {
        CAPABILITIES_GENERATION.fetch_add(1, Ordering::AcqRel);
    }
    changed
}

/// Registry snapshots key on this generation as well as the credential set.
pub fn capabilities_generation() -> u64 {
    CAPABILITIES_GENERATION.load(Ordering::Acquire)
}

pub(super) fn probed_models(c: &Credential) -> Option<Arc<ProbedModels>> {
    let provider = match c.provider.as_str() {
        "antigravity" => "antigravity",
        "codex" | "xai" if !is_api_key(c) => &c.provider,
        _ => Directory::for_key(c)?.provider(),
    };
    let answers = PROBED_MODELS.read().unwrap_or_else(PoisonError::into_inner);
    let (account, answer) = answers.get(&c.id)?;
    (answer.provider == provider && account.same(&AccountId::of(c))).then(|| answer.clone())
}

fn discovered(answer: Option<&ProbedModels>, mut models: Vec<Spec>, c: &Credential) -> Vec<Spec> {
    let Some(answer) = answer else {
        return models;
    };
    if c.provider == "antigravity" {
        // An answer that names none of our models says nothing about the account.
        if models.iter().any(|model| answer.available.contains(&model.id)) {
            models.retain_mut(|model| {
                model.supports_web_search |= answer.web_search.contains(&model.id.go_lower());
                answer.available.contains(&model.id)
            });
        }
        return models;
    }
    let mut configured = HashSet::new();
    if let Some(raw) = c.metadata.get("models") {
        for_each_model_name(raw, |name| {
            configured.insert(name.trim().go_lower());
        });
    }
    models.retain(|m| {
        answer.available.contains(&m.id)
            || configured.contains(&m.id.go_lower())
            || match answer.provider {
                "codex" => m.id.starts_with("gpt-image-"),
                "xai" => matches!(
                    m.id.as_str(),
                    "grok-tts"
                        | "grok-voice-tts-1.0"
                        | crate::xai_media::IMAGE_QUALITY_MODEL
                        | crate::xai_media::TRANSCRIPTION_MODEL
                ),
                _ => false,
            }
    });
    // Keep the richer built-in facts when the two lists overlap.
    let mut seen: HashSet<_> = models.iter().map(|m| m.id.clone()).collect();
    models.extend(answer.listed.iter().filter(|m| seen.insert(m.id.clone())).cloned());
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
    register(
        cfg,
        aliases,
        c,
        now,
        catalogs,
        &excluded_for(cfg, c),
        probed_models(c).as_deref(),
    )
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
    let answer = probed_models(c);
    let served = (!excluded.is_empty()).then(|| {
        register(cfg, aliases, c, now, catalogs, &excluded, answer.as_deref())
            .into_iter()
            .map(|m| m.id)
            .collect::<std::collections::HashSet<_>>()
    });
    register(cfg, aliases, c, now, catalogs, &[], answer.as_deref())
        .into_iter()
        .map(move |model| {
            let excluded = served.as_ref().is_some_and(|ids| !ids.contains(&model.id));
            (model, excluded)
        })
}

pub(super) fn register(
    cfg: &Config,
    aliases: &HashMap<String, Vec<OAuthAlias>>,
    c: &Credential,
    now: i64,
    catalogs: &crate::copilot::Catalogs,
    excluded: &[String],
    answer: Option<&ProbedModels>,
) -> Vec<Spec> {
    if c.disabled {
        return Vec::new();
    }
    let configured = config_models(c);
    let api_key = is_api_key(c);
    let provider = c.provider.trim().go_lower();
    if openai_compat(c) {
        let owned_by = c.attributes.get("compat_name").cloned().unwrap_or_default();
        let models = match answer {
            Some(answer) if api_key => key_models::qualify(Vec::new(), answer, excluded),
            _ => compat_models(&configured, &owned_by, now),
        };
        return apply_prefix(models, credential_prefix(c), cfg.routing.force_model_prefix);
    }
    let with_config = |channel_models: Vec<Spec>, owned_by: &str, kind: &str, metadata: &str| {
        if configured.is_empty() {
            channel_models
        } else {
            build_config_models(&configured, owned_by, kind, metadata, now)
        }
    };
    let relay = Directory::for_key(c).is_some_and(|d| d.relay);
    let mut models = match provider.as_str() {
        _ if let Some(answer) = answer.filter(|_| relay) => key_models::relay_models(&provider, answer),
        "gemini" | "gemini-interactions" => with_config(channel("gemini"), "google", "gemini", "gemini"),
        "vertex" if matches!(c.source, Source::Config { .. }) => {
            with_config(channel("vertex"), "google", "vertex", "vertex")
        }
        "vertex" => vertex_service_account_models(aliases, c, channel("vertex"), now),
        "aistudio" => channel("aistudio"),
        "antigravity" => discovered(answer, channel("antigravity"), c),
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
        "codex" => discovered(answer, codex_sign_in(c), c),
        "kimi" | "kimi-ai" | "kimi.ai" | "kimi.com" => channel("kimi"),
        "xai" if !api_key && configured.is_empty() => discovered(answer, static_channel("xai"), c),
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
    let key_directory = !relay && (provider == "meta" || (api_key && provider != "antigravity"));
    let mut models = if let Some(answer) = answer.filter(|_| key_directory) {
        key_models::qualify(models, answer, excluded)
    } else {
        apply_excluded(models, excluded)
    };
    crate::codex_images::name_types(&mut models);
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
