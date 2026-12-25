//! The built in model definitions of each channel.

use super::*;

/// `native_capabilities.web_search` of a static catalog model.
/// Go `GetStaticModelDefinitionsByChannel`: the static section a channel name selects,
/// through Go's getters (built-ins included); unknown names select nothing.
pub(super) fn static_channel(name: &str) -> Vec<Spec> {
    match name.trim().go_lower().as_str() {
        "claude" => channel("claude"),
        "gemini" | "gemini-interactions" => channel("gemini"),
        "vertex" => channel("vertex"),
        "aistudio" => channel("aistudio"),
        "codex" => codex_channel("codex-pro"),
        "kimi" | "kimi-ai" | "kimi.ai" | "kimi.com" => channel("kimi"),
        "antigravity" => channel("antigravity"),
        "xai" | "x-ai" | "grok" => with_xai_builtins(channel("xai")),
        "devin" => super::super::devin::models().iter().map(Spec::from_static).collect(),
        "meta" | "muse" => channel("meta"),
        _ => Vec::new(),
    }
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

/// The Images API models every Codex catalog carries (`codexBuiltinImage*ModelInfo`).
const CODEX_BUILTIN_IMAGES: [(&str, &str); 8] = [
    ("gpt-image-1.5", "GPT Image 1.5"),
    ("gpt-image-2", "GPT Image 2"),
    ("gpt-image-2.5-flare", "GPT Image 2.5 Flare"),
    ("gpt-image-2.5-sunburst", "GPT Image 2.5 Sunburst"),
    ("gpt-image-2.5", "GPT Image 2.5"),
    ("gpt-image-2.6-flare", "GPT Image 2.6 Flare"),
    ("gpt-image-2.6-sunburst", "GPT Image 2.6 Sunburst"),
    ("gpt-image-2.6", "GPT Image 2.6"),
];

/// Go `GetCodex*Models`: a plan catalog `WithCodexBuiltins`.
pub(super) fn codex_channel(name: &str) -> Vec<Spec> {
    upsert(channel(name), codex_builtins(), |m| &m.id)
}

/// Go `WithCodexBuiltins`' models.
fn codex_builtins() -> Vec<Spec> {
    CODEX_BUILTIN_IMAGES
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
fn upsert<T>(models: Vec<T>, extras: Vec<T>, id: impl Fn(&T) -> &str) -> Vec<T> {
    let keys: Vec<String> = extras.iter().map(|e| id(e).trim().go_lower()).collect();
    let mut out: Vec<T> = models
        .into_iter()
        .filter(|m| {
            let key = id(m).trim().go_lower();
            !key.is_empty() && !keys.contains(&key)
        })
        .collect();
    out.extend(extras);
    out
}

/// Go `GetStaticModelDefinitionsByChannel`: one channel of the current static catalog
/// with Go's built-ins; `None` for an unknown channel.
pub fn static_definitions(channel: &str) -> Option<Vec<ModelInfo>> {
    let section = |name: &str| pinned().channel(name).to_vec();
    let info = |specs: Vec<Spec>| specs.iter().map(Spec::to_info).collect();
    Some(match channel.trim().go_lower().as_str() {
        "claude" => section("claude"),
        "gemini" | "gemini-interactions" => section("gemini"),
        "vertex" => section("vertex"),
        "aistudio" => section("aistudio"),
        "codex" => upsert(section("codex-pro"), info(codex_builtins()), |m| &m.id),
        "kimi" | "kimi-ai" | "kimi.ai" | "kimi.com" => section("kimi"),
        "antigravity" => section("antigravity"),
        "xai" | "x-ai" | "grok" => upsert(section("xai"), info(xai_builtins()), |m| &m.id),
        "devin" => super::super::devin::models(),
        "meta" | "muse" => section("meta"),
        _ => return None,
    })
}

/// Go `WithXAIBuiltins`: the hard-coded image, video and speech models, appended after
/// the channel's models and replacing any with the same ID.
pub(super) fn with_xai_builtins(models: Vec<Spec>) -> Vec<Spec> {
    upsert(models, xai_builtins(), |m| &m.id)
}

fn xai_builtins() -> Vec<Spec> {
    const BUILTINS: [(&str, i64, &str, &str); 9] = [
        (
            "grok-imagine-image",
            1735689600,
            "Grok Imagine Image",
            "xAI Grok image generation model.",
        ),
        (
            "grok-imagine-image-quality",
            1735689600,
            "Grok Imagine Image Quality",
            "xAI Grok higher-fidelity image generation model.",
        ),
        (
            "grok-imagine-image-2.0",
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
