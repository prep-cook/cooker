//! The built in model definitions of each channel.

use super::*;

use std::borrow::Cow;

pub(super) fn static_channel(name: &str) -> Vec<Spec> {
    definitions(name)
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(Spec::from_static)
        .collect()
}

/// Go `LookupStaticModelInfoByChannel` over `models`, the section of `channel`: the
/// exact (trimmed) ID, or for `claude` its family entry.
pub(super) fn lookup_by_channel<'a>(models: &'a [Spec], channel: &str, id: &str) -> Option<&'a Spec> {
    let id = id.trim();
    if id.is_empty() {
        return None;
    }
    models.iter().find(|m| m.id == id).or_else(|| {
        if !channel.trim().eq_ignore_ascii_case("claude") {
            return None;
        }
        super::super::claude_family_ids(id)
            .into_iter()
            .find_map(|family| models.iter().find(|m| m.id == family))
    })
}

pub(super) fn native_web_search(info: &ModelInfo) -> Option<bool> {
    info.raw
        .get("native_capabilities")
        .and_then(|c| c.get("web_search"))
        .and_then(Value::as_bool)
}

/// Go `normalizeCompatConfigModalities`: lowercase, trimmed, unique, in order.
pub(super) fn normalize_modalities(raw: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    raw.iter()
        .map(|m| m.trim().go_lower())
        .filter(|m| !m.is_empty() && seen.insert(m.clone()))
        .collect()
}

pub(super) fn channel(name: &str) -> Vec<Spec> {
    pinned().channel(name).iter().map(Spec::from_static).collect()
}

/// Go `GetCodex*Models`: a plan catalog `WithCodexBuiltins`.
pub(super) fn codex_channel(name: &str) -> Vec<Spec> {
    with_builtins(name, codex_builtins())
        .iter()
        .map(Spec::from_static)
        .collect()
}

pub(super) fn codex_sign_in(credential: &Credential) -> Vec<Spec> {
    if crate::codex_images::free_plan(credential) {
        return channel("codex-free");
    }
    let plan = credential
        .attributes
        .get("plan_type")
        .map(|p| p.trim().go_lower())
        .unwrap_or_default();
    codex_channel(match plan.as_str() {
        "plus" => "codex-plus",
        "team" | "business" | "go" => "codex-team",
        _ => "codex-pro",
    })
}

/// Images API models for accounts that can serve them.
fn codex_builtins() -> Vec<Spec> {
    crate::codex_images::MODELS
        .map(|(id, display_name)| Spec {
            id: id.into(),
            object: "model".into(),
            // 2024-01-01.
            created: 1_704_067_200,
            owned_by: "openai".into(),
            kind: "openai".into(),
            display_name: display_name.into(),
            version: id.into(),
            ..Spec::default()
        })
        .into()
}

/// Go `upsertModelInfos`: `extras` replace same-ID models (trimmed, case-insensitive)
/// and come last; models with an empty ID are dropped.
fn with_builtins(section: &str, extras: Vec<Spec>) -> Vec<ModelInfo> {
    let keys: Vec<_> = extras.iter().map(|m| m.id.trim().go_lower()).collect();
    let mut out: Vec<_> = pinned()
        .channel(section)
        .iter()
        .filter(|m| {
            let key = m.id.trim().go_lower();
            !key.is_empty() && !keys.contains(&key)
        })
        .cloned()
        .collect();
    out.extend(extras.iter().map(Spec::to_info));
    out
}

/// Go `GetStaticModelDefinitionsByChannel`: one channel of the current static catalog
/// with Go's built-ins; `None` for an unknown channel.
pub fn static_definitions(channel: &str) -> Option<Vec<ModelInfo>> {
    definitions(channel).map(Cow::into_owned)
}

fn definitions(channel: &str) -> Option<Cow<'static, [ModelInfo]>> {
    let channel = channel.trim().go_lower();
    let section = match channel.as_str() {
        "claude" | "vertex" | "aistudio" | "antigravity" | "copilot" => &channel,
        "gemini" | "gemini-interactions" => "gemini",
        "kimi" | "kimi-ai" | "kimi.ai" | "kimi.com" => "kimi",
        "meta" | "muse" => "meta",
        "codex" => return Some(Cow::Owned(with_builtins("codex-pro", codex_builtins()))),
        "xai" | "x-ai" | "grok" => return Some(Cow::Owned(with_builtins("xai", xai_builtins()))),
        "devin" => return Some(Cow::Owned(super::super::devin::models())),
        _ => return None,
    };
    Some(Cow::Borrowed(pinned().channel(section)))
}

fn xai_builtins() -> Vec<Spec> {
    use crate::xai_media::{IMAGE_20_MODEL, IMAGE_MODEL, IMAGE_QUALITY_MODEL};
    const BUILTINS: [(&str, i64, &str, &str); 9] = [
        (
            IMAGE_MODEL,
            1735689600,
            "Grok Imagine Image",
            "xAI Grok image generation model.",
        ),
        (
            IMAGE_QUALITY_MODEL,
            1735689600,
            "Grok Imagine Image Quality",
            "xAI Grok higher-fidelity image generation model.",
        ),
        (
            IMAGE_20_MODEL,
            1786060800,
            "Grok Imagine Image 2.0",
            "xAI Grok image generation model.",
        ),
        (
            "grok-imagine-video",
            1735689600,
            "Grok Imagine Video",
            "xAI Grok video generation model.",
        ),
        (
            "grok-imagine-video-1.5",
            1735689600,
            "Grok Imagine Video 1.5",
            "xAI Grok video generation model.",
        ),
        (
            "grok-imagine-video-1.5-lite",
            1735689600,
            "Grok Imagine Video 1.5 Lite",
            "xAI Grok lower-cost video generation model.",
        ),
        (
            "grok-imagine-video-1.5-preview",
            1735689600,
            "Grok Imagine Video 1.5 Preview",
            "Compatibility alias for the xAI Grok video generation model.",
        ),
        (
            "grok-tts",
            1773619200,
            "Grok TTS",
            "xAI Grok unary text-to-speech model.",
        ),
        (
            "grok-voice-tts-1.0",
            1773619200,
            "Grok Voice TTS 1.0",
            "xAI Grok unary text-to-speech model.",
        ),
    ];
    BUILTINS
        .iter()
        .map(|(id, created, display, description)| Spec {
            id: (*id).into(),
            object: "model".into(),
            created: *created,
            owned_by: "xai".into(),
            kind: "xai".into(),
            display_name: (*display).into(),
            name: (*id).into(),
            description: (*description).into(),
            ..Spec::default()
        })
        .collect()
}
