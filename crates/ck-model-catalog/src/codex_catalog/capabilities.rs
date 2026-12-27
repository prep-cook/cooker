//! The capability fields of an entry, from its model and providers.

use super::*;

/// `applyCodexClientModelCapabilities`: modalities and thinking narrowed to what every
/// routing provider declares (non-Codex aliases always constrain).
pub(super) fn apply_capabilities(
    entry: &mut Map,
    id: &str,
    metadata_id: &str,
    info: Option<&ModelFacts>,
    registry: &dyn Registry,
    version: &str,
) {
    if info.is_some_and(|i| i.kind == IMAGE_MODEL_TYPE) {
        hide(entry);
        return;
    }
    let providers = providers(id, registry);
    let alias = !metadata_id.is_empty() && !id.go_eq_fold(metadata_id);
    let provider_info = |provider: &str| {
        registry
            .lookup(id, Some(provider))
            .or_else(|| base_of(id).and_then(|base| registry.lookup(base, Some(provider))))
    };
    let mut modalities: Option<Vec<String>> = None;
    for provider in &providers {
        let Some(p_info) = provider_info(provider) else {
            continue;
        };
        let codex = provider.trim().eq_ignore_ascii_case("codex");
        if (!codex && alias) || p_info.explicit_input_modalities {
            modalities = Some(match modalities {
                None => p_info.input_modalities.clone(),
                Some(current) => intersect(&current, &p_info.input_modalities),
            });
        }
    }
    if modalities.is_none()
        && let Some(info) = info.filter(|i| i.explicit_input_modalities)
    {
        modalities = Some(info.input_modalities.clone());
    }
    if let Some(modalities) = modalities {
        set_modalities(entry, filter_modalities(&modalities));
    }
    let mut thinking: Option<ThinkingSupport> = None;
    let mut constrained = false;
    for provider in &providers {
        let Some(p_info) = provider_info(provider) else {
            continue;
        };
        let codex = provider.trim().eq_ignore_ascii_case("codex");
        if (!codex && alias) || p_info.explicit_thinking {
            constrained = true;
            let p_thinking = p_info.thinking.clone().unwrap_or_default();
            thinking = Some(match thinking {
                None => p_thinking,
                Some(current) => intersect_thinking(&current, &p_thinking),
            });
        }
    }
    if !constrained && let Some(info) = info.filter(|i| i.explicit_thinking) {
        thinking = Some(info.thinking.clone().unwrap_or_default());
        constrained = true;
    }
    if constrained && let Some(thinking) = thinking {
        apply_thinking(entry, &thinking, version);
    }
}

pub(super) fn apply_max_tokens(entry: &mut Map, model: &Map) {
    let max = limit(model, ["max_completion_tokens", "outputTokenLimit"]);
    if max > 0 {
        entry.insert("max_tokens".into(), number(max));
    }
}

/// `applyCPAWebSearchCapability`: only CPA's own clients see `cpa_capabilities`.
pub(super) fn apply_web_search(entry: &mut Map, id: &str, registry: &dyn Registry, version: &str) {
    entry.remove("cpa_capabilities");
    if version != "cpa" {
        return;
    }
    if let Some(supported) = registry.web_search(id.trim()) {
        entry.insert(
            "cpa_capabilities".into(),
            GoValue::Object(BTreeMap::from([("web_search".to_owned(), GoValue::Bool(supported))])),
        );
    }
}

/// `applyCodexClientProviderCapabilities`.
pub(super) fn apply_provider_capabilities(entry: &mut Map, id: &str, registry: &dyn Registry) {
    if !pure_codex(id, registry) {
        entry.insert("prefer_websockets".into(), GoValue::Bool(false));
        entry.insert("service_tiers".into(), GoValue::Array(Vec::new()));
        null_required_options(entry);
    }
}

/// `nullCodexClientRequiredOptions`: keys Codex requires, cleared for non-Codex models,
/// which also get direct tool calls without Responses lite or effort updates.
pub(super) fn null_required_options(entry: &mut Map) {
    for key in ["apply_patch_tool_type", "upgrade", "availability_nux"] {
        entry.insert(key.into(), GoValue::Null);
    }
    entry.insert("tool_mode".into(), GoValue::String("direct".into()));
    entry.insert("use_responses_lite".into(), GoValue::Bool(false));
    entry.insert("supports_reasoning_effort_updates".into(), GoValue::Bool(false));
}

/// Only Codex takes `text.verbosity`: a model with another route does not offer it.
pub(super) fn apply_verbosity(entry: &mut Map, id: &str, registry: &dyn Registry) {
    if !pure_codex(id, registry) {
        entry.insert("support_verbosity".into(), GoValue::Bool(false));
        entry.insert("default_verbosity".into(), GoValue::Null);
    }
}

/// `useCompactCodexClientInstructions`.
pub(super) fn compact_instructions(entry: &mut Map) {
    entry.insert(
        "base_instructions".into(),
        GoValue::String(FALLBACK_INSTRUCTIONS.into()),
    );
    let mut messages = Map::new();
    messages.insert(
        "instructions_template".into(),
        GoValue::String(FALLBACK_INSTRUCTIONS.into()),
    );
    for key in [
        "instructions_variables",
        "approvals",
        "collaboration_modes",
        "auto_review",
        "permissions",
        "multi_agent",
    ] {
        messages.insert(key.into(), GoValue::Null);
    }
    entry.insert("model_messages".into(), GoValue::Object(messages));
}

/// `allCodexClientProvidersAre`: served, and only by `name`.
fn all_providers_are(providers: &[String], name: &str) -> bool {
    !providers.is_empty() && providers.iter().all(|p| p.trim().go_eq_fold(name))
}

/// `isPureCodexProvider`: served, and only by Codex.
pub(super) fn pure_codex(id: &str, registry: &dyn Registry) -> bool {
    all_providers_are(&providers(id, registry), "codex")
}

/// `applyCodexClientSearchToolSupport`: `supports_search_tool` stays only where every
/// route can close Codex's client tool_search loop: a pure Codex template model, or a
/// pure Claude model whose every credential has native tool search (`tool_search`, set
/// while `upstream.claude.tool-search` is on).
pub(super) fn apply_search_tool(
    entry: &mut Map,
    id: &str,
    template: bool,
    registry: &dyn Registry,
    tool_search: Option<&dyn Fn(&str) -> bool>,
) {
    if !matches!(entry.get("supports_search_tool"), Some(GoValue::Bool(true))) {
        return;
    }
    let providers = providers(id, registry);
    if all_providers_are(&providers, "claude") && tool_search.is_some_and(|supports| supports(id)) {
        return;
    }
    if !template || !all_providers_are(&providers, "codex") {
        entry.insert("supports_search_tool".into(), GoValue::Bool(false));
    }
}

/// `applyCodexClientApplyPatchCapability`: `freeform` only for text models every route
/// supports, or without `enable-apply-patch`, for templates that declare it.
pub(super) fn apply_patch_capability(entry: &mut Map, id: &str, capability: Option<&dyn Fn(&str) -> bool>) {
    let template_supported = matches!(entry.get("apply_patch_tool_type"), Some(GoValue::String(s)) if s == "freeform");
    entry.insert("apply_patch_tool_type".into(), GoValue::Null);
    let lower = id.trim().go_lower();
    let base = lower.rfind('/').map_or(lower.as_str(), |i| lower[i + 1..].trim());
    if image_or_video(base) {
        return;
    }
    let (mut text, mut declared) = (false, false);
    if let Some(GoValue::Array(modalities)) = entry.get("input_modalities") {
        declared = !modalities.is_empty();
        text = modalities
            .iter()
            .any(|m| matches!(m, GoValue::String(s) if s == "text"));
    }
    let hidden = matches!(entry.get("visibility"), Some(GoValue::String(s)) if s == "hide");
    if !text && (declared || hidden) {
        return;
    }
    let Some(capability) = capability else {
        if template_supported {
            entry.insert("apply_patch_tool_type".into(), GoValue::String("freeform".into()));
        }
        return;
    };
    if capability(id.trim()) {
        entry.insert("apply_patch_tool_type".into(), GoValue::String("freeform".into()));
    }
}
