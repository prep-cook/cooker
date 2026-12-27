// The Codex client catalog store is ck-provider `registry::codex_client_models`.
//! The model catalog official Codex clients fetch with `GET /v1/models?client_version=`
//! (internal/client/codex/models/models.go and apply_patch.go), and the Codex client
//! catalog store it is built from (internal/registry/codex_client_models.go).
//!
//! Catalog models served by this proxy keep their template, adjusted to what the
//! routing providers support; every other model is synthesized from the `gpt-5.5`
//! template with compact instructions. Entries are Go maps, so the output has Go's
//! sorted keys and float64 numbers.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use ck_provider::registry::ThinkingSupport;
use ck_provider::registry::codex_client_models::snapshot;
use ck_provider::{codex_images, xai_media};

use ck_provider::gostr::GoStr;
use ck_provider::json::GoValue;

type Map = BTreeMap<String, GoValue>;

/// `registry.OpenAIImageModelType`.
const IMAGE_MODEL_TYPE: &str = "openai-image";
const FALLBACK_INSTRUCTIONS: &str = "You are Codex, a coding agent. You and the user share one workspace.";
const LEVELS: [&str; 8] = ["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"];
const LEGACY_LEVELS: [&str; 6] = ["none", "minimal", "low", "medium", "high", "xhigh"];

/// The catalog's models by slug and the `gpt-5.5` default template, parsed once per
/// revision (`loadCodexClientModelTemplates`).
struct Templates {
    by_slug: HashMap<String, Map>,
    default: Map,
}

fn templates() -> Option<Arc<Templates>> {
    static CACHE: Mutex<Option<(u64, Option<Arc<Templates>>)>> = Mutex::new(None);
    let (raw, revision) = snapshot();
    let mut cache = CACHE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((cached, templates)) = cache.as_ref()
        && *cached == revision
    {
        return templates.clone();
    }
    let parsed = GoValue::parse_f64(&raw).and_then(|root| {
        let mut root = root.into_object().ok()?;
        let models = root.remove("models")?.into_array().ok()?;
        let mut by_slug = HashMap::new();
        let mut default = None;
        for model in models {
            let Ok(model) = model.into_object() else {
                continue;
            };
            let slug = string(&model, "slug");
            if !slug.is_empty() {
                // `gpt-5.5`, else the catalog's first model.
                if default.is_none() || slug == "gpt-5.5" {
                    default = Some(model.clone());
                }
                by_slug.insert(slug, model);
            }
        }
        let default = default?;
        Some(Arc::new(Templates { by_slug, default }))
    });
    *cache = Some((revision, parsed.clone()));
    parsed
}

/// Largest template a listing may repeat, about twice the largest real one.
const MAX_TEMPLATE: usize = 256 << 10;
/// Largest template without its instructions, which is what a synthesized entry copies
/// for every model outside the catalog. Real ones take about 3 KiB.
const MAX_COPIED_FIELDS: usize = 16 << 10;

/// Refuses a catalog whose templates would turn a listing of many models into a huge
/// response.
pub(crate) fn check_template_sizes(data: &[u8]) -> Result<(), String> {
    let models = GoValue::parse_f64(data)
        .and_then(|root| root.into_object().ok()?.remove("models")?.into_array().ok())
        .unwrap_or_default();
    for model in models {
        let Ok(mut model) = model.into_object() else {
            continue;
        };
        let size = |model: &Map| GoValue::Object(model.clone()).marshal_no_html().len();
        let whole = size(&model);
        compact_instructions(&mut model);
        if whole > MAX_TEMPLATE || size(&model) > MAX_COPIED_FIELDS {
            return Err("Codex client model catalog template is too large".into());
        }
    }
    Ok(())
}

// ------------------------------------------------------------------------ the builder

/// What the model registry knows about one model (Go `*registry.ModelInfo`).
#[derive(Debug, Clone, Default)]
pub struct ModelFacts {
    pub id: String,
    pub kind: String,
    pub owned_by: String,
    pub display_name: String,
    pub description: String,
    pub context_length: i64,
    pub metadata_model_id: String,
    pub thinking: Option<ThinkingSupport>,
    pub explicit_thinking: bool,
    pub input_modalities: Vec<String>,
    pub explicit_input_modalities: bool,
}

/// The registry queries the catalog makes.
pub trait Registry {
    /// `registry.LookupModelInfo(id[, provider])`.
    fn lookup(&self, id: &str, provider: Option<&str>) -> Option<ModelFacts>;
    /// `GetModelProviders`.
    fn providers(&self, id: &str) -> Vec<String>;
    /// `GetResponsesWebSearchCapability`: `None` when unknown.
    fn web_search(&self, id: &str) -> Option<bool>;
}

/// `BuildResponseForClientWithToolCapabilities`: `{"models": [...]}` for `available`
/// (Go's `GetAvailableModels("openai")` maps). `apply_patch` is set when the
/// `client.codex.enable-apply-patch` capability check applies, `tool_search` while
/// `upstream.claude.tool-search` is on (`SupportsNativeToolSearchForModel`). `metadata` is
/// the configured catalog fallback ([`metadata()`]).
pub fn build_response(
    available: &[Map],
    registry: &dyn Registry,
    apply_patch: Option<&dyn Fn(&str) -> bool>,
    tool_search: Option<&dyn Fn(&str) -> bool>,
    optimize_multi_agent_v2: bool,
    client_version: &str,
    metadata: &Metadata,
) -> GoValue {
    let models = build_models(
        available,
        registry,
        apply_patch,
        tool_search,
        optimize_multi_agent_v2,
        client_version,
        metadata,
    )
    .map_or(GoValue::Null, |models| {
        GoValue::Array(models.into_iter().map(GoValue::Object).collect())
    });
    GoValue::Object(BTreeMap::from([("models".to_owned(), models)]))
}

mod projection;
pub use projection::{Metadata, metadata};
use projection::{drop_template_fields, project_metadata};

/// `MarshalCompact`: one JSON line without HTML escaping.
pub fn marshal_compact(payload: &GoValue) -> Vec<u8> {
    payload.marshal_no_html()
}

fn build_models(
    available: &[Map],
    registry: &dyn Registry,
    apply_patch: Option<&dyn Fn(&str) -> bool>,
    tool_search: Option<&dyn Fn(&str) -> bool>,
    optimize: bool,
    version: &str,
    metadata: &Metadata,
) -> Option<Vec<Map>> {
    let templates = templates()?;
    let mut result = Vec::with_capacity(available.len());
    for model in available {
        let id = string(model, "id");
        if id.is_empty() {
            continue;
        }
        let metadata_id = metadata_model_id(&id, registry);
        let edits = metadata.get(&id).map_or(&[][..], Vec::as_slice);
        if let Some(template) = templates.by_slug.get(&metadata_id) {
            let mut entry = template.clone();
            entry.insert("slug".into(), GoValue::String(id.clone()));
            let info = registry.lookup(&id, None);
            apply_capabilities(&mut entry, &id, &metadata_id, info.as_ref(), registry, version);
            for key in ["display_name", "description", "base_instructions"] {
                let value = string(model, key);
                if !value.is_empty() {
                    entry.insert(key.into(), GoValue::String(value));
                }
            }
            let max_context = int(model, "max_context_length");
            if max_context > 0 {
                entry.insert("context_window".into(), number(max_context));
                entry.insert("max_context_window".into(), number(max_context));
            }
            apply_max_tokens(&mut entry, model);
            if let Some(thinking) = thinking_support(model) {
                apply_thinking(&mut entry, &thinking, version);
            }
            apply_provider_capabilities(&mut entry, &id, registry);
            apply_verbosity(&mut entry, &id, registry);
            apply_search_tool(&mut entry, &id, true, registry, tool_search);
            apply_web_search(&mut entry, &id, registry, version);
            sanitize_reasoning(&mut entry, version);
            apply_visibility(&mut entry, &id);
            if optimize {
                entry.insert("multi_agent_version".into(), GoValue::String("v2".into()));
            }
            apply_devin_display_name(&mut entry, &id, model, registry);
            apply_patch_capability(&mut entry, &id, apply_patch);
            project_metadata(&mut entry, edits, version);
            result.push(entry);
            continue;
        }
        let mut entry = templates.default.clone();
        drop_template_fields(&mut entry, edits);
        apply_model_metadata(&mut entry, &id, model, optimize, version, registry);
        apply_verbosity(&mut entry, &id, registry);
        apply_max_tokens(&mut entry, model);
        apply_search_tool(&mut entry, &id, false, registry, tool_search);
        apply_web_search(&mut entry, &id, registry, version);
        sanitize_reasoning(&mut entry, version);
        apply_visibility(&mut entry, &id);
        apply_devin_display_name(&mut entry, &id, model, registry);
        apply_patch_capability(&mut entry, &id, apply_patch);
        project_metadata(&mut entry, edits, version);
        result.push(entry);
    }
    apply_non_template_priorities(&mut result, &templates, registry);
    result.sort_by_key(priority);
    Some(result)
}

/// `stringModelValue`: a string field, trimmed.
fn string(model: &Map, key: &str) -> String {
    match model.get(key) {
        Some(GoValue::String(s)) => s.trim().to_owned(),
        _ => String::new(),
    }
}

/// `intModelValue`: a numeric field as Go's `int`.
fn int(model: &Map, key: &str) -> i64 {
    match model.get(key) {
        Some(GoValue::Number(n)) => n.parse::<f64>().map_or(0, |f| f as i64),
        _ => 0,
    }
}

fn limit(model: &Map, keys: [&str; 2]) -> i64 {
    keys.into_iter()
        .map(|key| int(model, key))
        .find(|&n| n > 0)
        .unwrap_or(0)
}

fn number(n: i64) -> GoValue {
    GoValue::Number(n.to_string())
}

/// `codexClientModelPriority`: 100 unless set.
fn priority(model: &Map) -> i64 {
    match model.get("priority") {
        Some(GoValue::Number(n)) => n.parse::<f64>().map_or(100, |f| f as i64),
        _ => 100,
    }
}

fn base_of(id: &str) -> Option<&str> {
    id.find('/').map(|i| id[i + 1..].trim())
}

/// `codexClientMetadataModelID`.
fn metadata_model_id(id: &str, registry: &dyn Registry) -> String {
    let id = id.trim();
    if let Some(metadata) = registry
        .lookup(id, None)
        .map(|i| i.metadata_model_id.trim().to_owned())
        .filter(|m| !m.is_empty())
    {
        return metadata;
    }
    if let Some(base) = base_of(id) {
        if let Some(metadata) = registry
            .lookup(base, None)
            .map(|i| i.metadata_model_id.trim().to_owned())
            .filter(|m| !m.is_empty())
        {
            return metadata;
        }
        return base.to_owned();
    }
    id.to_owned()
}

/// Providers for `id`, else for the part after its first `/`.
fn providers(id: &str, registry: &dyn Registry) -> Vec<String> {
    let found = registry.providers(id);
    if found.is_empty()
        && let Some(base) = base_of(id)
    {
        return registry.providers(base);
    }
    found
}

fn hide(entry: &mut Map) {
    entry.insert("visibility".into(), GoValue::String("hide".into()));
    entry.remove("input_modalities");
    entry.remove("supports_image_detail_original");
}

fn set_modalities(entry: &mut Map, modalities: Vec<GoValue>) {
    let image = modalities
        .iter()
        .any(|m| matches!(m, GoValue::String(s) if s == "image"));
    entry.insert("input_modalities".into(), GoValue::Array(modalities));
    if image {
        entry.insert("supports_image_detail_original".into(), GoValue::Bool(true));
    } else {
        entry.remove("supports_image_detail_original");
    }
}

mod capabilities;
use capabilities::*;

mod thinking;
use thinking::*;

/// `applyCodexClientModelMetadata`: a synthesized entry for a model outside the catalog.
fn apply_model_metadata(
    entry: &mut Map,
    id: &str,
    model: &Map,
    optimize: bool,
    version: &str,
    registry: &dyn Registry,
) {
    let info = registry.lookup(id, None);
    let mut display_name = string(model, "display_name");
    let mut description = string(model, "description");
    let mut context = limit(model, ["context_length", "inputTokenLimit"]);
    let mut thinking = thinking_support(model);
    if let Some(info) = &info {
        if !info.display_name.is_empty() {
            display_name.clone_from(&info.display_name);
        }
        if !info.description.is_empty() {
            description.clone_from(&info.description);
        }
        if context <= 0 && info.context_length > 0 {
            context = info.context_length;
        }
        if info.kind == IMAGE_MODEL_TYPE {
            hide(entry);
        } else {
            let modalities = filter_modalities(&info.input_modalities);
            if !modalities.is_empty() {
                set_modalities(entry, modalities);
            }
        }
        if thinking.is_none() {
            thinking.clone_from(&info.thinking);
        }
    }
    if let Some(thinking) = &thinking {
        apply_thinking(entry, thinking, version);
    }
    let max_context = int(model, "max_context_length");
    if max_context > 0 {
        context = max_context;
    }
    if display_name.is_empty() {
        display_name = id.to_owned();
    }
    if description.is_empty() {
        description = id.to_owned();
    }
    entry.insert("slug".into(), GoValue::String(id.to_owned()));
    entry.insert("display_name".into(), GoValue::String(display_name));
    entry.insert("description".into(), GoValue::String(description));
    entry.insert("prefer_websockets".into(), GoValue::Bool(false));
    if optimize {
        entry.insert("multi_agent_version".into(), GoValue::String("v2".into()));
    }
    entry.insert("service_tiers".into(), GoValue::Array(Vec::new()));
    null_required_options(entry);
    if context > 0 {
        entry.insert("context_window".into(), number(context));
        entry.insert("max_context_window".into(), number(context));
    }
    if let Some(plans) = model.get("available_in_plans") {
        entry.insert("available_in_plans".into(), plans.clone());
    }
    // Codex 0.156+ caps a model_catalog_url body at 1 MiB: synthesized entries carry
    // short instructions instead of the template's.
    compact_instructions(entry);
}

/// `codexClientThinkingSupport`: the model's own `thinking` object.
fn thinking_support(model: &Map) -> Option<ThinkingSupport> {
    match model.get("thinking") {
        None | Some(GoValue::Null) => None,
        Some(value) => serde_json::from_slice(&value.marshal()).ok(),
    }
}

/// `isCodexClientImageOrVideoModel` IDs (image, video and speech models), always hidden.
fn image_or_video(id: &str) -> bool {
    let target = base_of(id).unwrap_or(id.trim());
    if codex_images::is_model(target) || xai_media::IMAGE_MODELS.contains(&target) {
        return true;
    }
    matches!(
        target,
        "grok-imagine-video"
            | "grok-imagine-video-1.5"
            | "grok-imagine-video-1.5-lite"
            | "grok-imagine-video-1.5-preview"
            | "grok-tts"
            | "grok-voice-tts-1.0"
    )
}

fn apply_visibility(entry: &mut Map, id: &str) {
    if image_or_video(id) {
        entry.insert("visibility".into(), GoValue::String("hide".into()));
    }
}

/// `filterCodexInputModalities`: text and image, in order, once each.
fn filter_modalities(modalities: &[String]) -> Vec<GoValue> {
    let mut seen = HashSet::new();
    modalities
        .iter()
        .map(|m| m.trim().go_lower())
        .filter(|m| (m == "text" || m == "image") && seen.insert(m.clone()))
        .map(GoValue::String)
        .collect()
}

/// `applyCodexClientDevinDisplayName`: Devin models end in " (Devin)".
fn apply_devin_display_name(entry: &mut Map, id: &str, model: &Map, registry: &dyn Registry) {
    if !is_devin(id, model, entry, registry) {
        return;
    }
    let mut display = string(entry, "display_name");
    if display.is_empty() {
        display = id.to_owned();
    }
    let trimmed = display.trim();
    if trimmed.ends_with(" (Devin)") {
        return;
    }
    let lower = trimmed.go_lower();
    let renamed = if lower.ends_with(" (devin)") {
        format!("{} (Devin)", &trimmed[..trimmed.len() - " (devin)".len()])
    } else if lower.ends_with("(devin)") {
        format!("{} (Devin)", trimmed[..trimmed.len() - "(devin)".len()].trim())
    } else {
        format!("{trimmed} (Devin)")
    };
    entry.insert("display_name".into(), GoValue::String(renamed));
}

/// `isCodexClientDevinModel`.
fn is_devin(id: &str, model: &Map, entry: &Map, registry: &dyn Registry) -> bool {
    let devin_path = |s: &str| {
        let s = s.trim().go_lower();
        s.starts_with("devin/") || s.find('/').is_some_and(|i| s[i + 1..].starts_with("devin/"))
    };
    let marked = |m: &Map| {
        string(m, "type").eq_ignore_ascii_case("devin") || string(m, "owned_by").eq_ignore_ascii_case("cognition")
    };
    if devin_path(id) || devin_path(&string(entry, "slug")) || marked(entry) || marked(model) {
        return true;
    }
    let devin_info = |info: &ModelFacts| {
        info.kind.eq_ignore_ascii_case("devin")
            || info.owned_by.eq_ignore_ascii_case("cognition")
            || info.id.go_lower().starts_with("devin/")
    };
    match registry.lookup(id, None) {
        Some(info) => {
            if devin_info(&info) {
                return true;
            }
        }
        None => {
            if let Some(info) = base_of(id).and_then(|base| registry.lookup(base, None))
                && devin_info(&info)
            {
                return true;
            }
        }
    }
    providers(id, registry)
        .iter()
        .any(|p| p.trim().eq_ignore_ascii_case("devin"))
}

/// `applyCodexClientNonTemplatePriorities`: synthesized entries after every template,
/// ordered by display name.
fn apply_non_template_priorities(result: &mut [Map], templates: &Templates, registry: &dyn Registry) {
    if result.is_empty() {
        return;
    }
    let base = templates.by_slug.values().map(priority).fold(0, i64::max);
    let mut pending: Vec<(usize, String, String)> = result
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            let slug = string(entry, "slug");
            if templates.by_slug.contains_key(&metadata_model_id(&slug, registry)) {
                return None;
            }
            let mut display = string(entry, "display_name");
            if display.is_empty() {
                display.clone_from(&slug);
            }
            Some((index, display, slug))
        })
        .collect();
    pending.sort_by(|a, b| a.1.go_lower().cmp(&b.1.go_lower()).then_with(|| a.2.cmp(&b.2)));
    for (rank, (index, _, _)) in pending.into_iter().enumerate() {
        result[index].insert("priority".into(), number(base + 100 * (rank as i64 + 1)));
    }
}

#[cfg(test)]
#[path = "codex_catalog_tests.rs"]
mod tests;
