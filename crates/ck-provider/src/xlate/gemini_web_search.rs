//! Responses web search over Gemini grounding
//! (internal/translator/gemini/openai/responses/gemini_openai-responses_web_search.go).

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::json::{self as gj, Kind, Res};
use crate::registry::{self, ModelInfo};

use crate::xlate::common::{go_lower, go_runes, trim_space};

mod citations;

pub(crate) use citations::{PartMapping, merge_citations, merge_grounding_metadata, url_citations};

fn native_web_search(info: &Option<ModelInfo>) -> Option<bool> {
    info.as_ref()?
        .raw
        .get("native_capabilities")?
        .get("web_search")?
        .as_bool()
}

fn supports_web_search_flag(info: &Option<ModelInfo>) -> bool {
    info.as_ref()
        .and_then(|i| i.raw.get("supports_web_search"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

/// normalizeAntigravityCapabilityModelID.
fn normalize_antigravity_model(id: &str) -> String {
    let mut id = go_lower(id.trim().as_bytes());
    if let Some(open) = id.iter().rposition(|&c| c == b'(')
        && id.ends_with(b")")
    {
        id = trim_space(&id[..open]).to_vec();
    }
    String::from_utf8_lossy(&id).into_owned()
}

/// registry.AntigravityWebSearchModelFor(model) != "": the first available Antigravity
/// model with this normalized ID decides.
pub(crate) fn antigravity_web_search(model: &str) -> bool {
    let wanted = normalize_antigravity_model(model);
    if wanted.is_empty() {
        return false;
    }
    for info in registry::available_models_by_provider("antigravity") {
        let id = normalize_antigravity_model(&info.id);
        if !id.is_empty() && id == wanted {
            return supports_web_search_flag(&Some(info));
        }
    }
    false
}

/// ModelSupportsWebSearch: catalog `native_capabilities.web_search` (an explicit false
/// vetoes), then Antigravity's dynamic capability.
pub(crate) fn model_supports_web_search(model: &str) -> bool {
    let info = registry::lookup_model(model, None);
    let info_ag = registry::lookup_model(model, Some("antigravity"));
    let (native, native_ag) = (native_web_search(&info), native_web_search(&info_ag));
    if native == Some(false) || native_ag == Some(false) {
        return false;
    }
    if native == Some(true) || native_ag == Some(true) {
        return true;
    }
    antigravity_web_search(model) || supports_web_search_flag(&info) || supports_web_search_flag(&info_ag)
}

/// isResponsesWebSearchToolType.
pub(crate) fn is_web_search_tool_type(kind: &[u8]) -> bool {
    matches!(
        kind,
        b"web_search" | b"web_search_2025_08_26" | b"web_search_preview" | b"web_search_preview_2025_03_11"
    )
}

/// HasResponsesWebSearchTool.
pub(crate) fn has_web_search_tool(root: &Res<'_>) -> bool {
    let tools = root.get("tools");
    tools.is_array()
        && tools
            .array()
            .iter()
            .any(|t| is_web_search_tool_type(&t.get("type").bytes()))
}

/// HasOnlyResponsesWebSearchTools: at least one tool, and every tool a web search.
pub(crate) fn has_only_web_search_tools(root: &Res<'_>) -> bool {
    let tools = root.get("tools");
    if !tools.is_array() {
        return false;
    }
    let tools = tools.array();
    !tools.is_empty() && tools.iter().all(|t| is_web_search_tool_type(&t.get("type").bytes()))
}

/// AllowsResponsesWebSearchToolChoice.
pub(crate) fn allows_web_search_tool_choice(root: &Res<'_>) -> bool {
    let choice = root.get("tool_choice");
    if !choice.exists() {
        return true;
    }
    if choice.kind == Kind::String {
        return matches!(choice.s.as_ref(), b"" | b"auto" | b"required");
    }
    if !choice.is_object() {
        return false;
    }
    let kind = choice.get("type").bytes();
    match kind.as_ref() {
        b"" | b"auto" | b"required" => true,
        k if is_web_search_tool_type(k) => true,
        b"allowed_tools" => {
            let tools = choice.get("tools");
            tools.is_array()
                && tools
                    .array()
                    .iter()
                    .any(|t| is_web_search_tool_type(&t.get("type").bytes()))
        }
        _ => false,
    }
}

/// ExtractResponsesWebSearchQuery: string input, flat input_text parts, the last user
/// message's text, then the instructions.
pub(crate) fn extract_query(root: &Res<'_>) -> Vec<u8> {
    let input = root.get("input");
    if input.kind == Kind::String {
        return trim_space(&input.s).to_vec();
    }
    if input.is_array() {
        let items = input.array();
        let mut flat: Vec<Vec<u8>> = vec![];
        let mut is_flat = true;
        for item in &items {
            if item.get("type").bytes().as_ref() == b"input_text" {
                let text = trim_space(&item.get("text").bytes()).to_vec();
                if !text.is_empty() {
                    flat.push(text);
                }
            } else if item.get("role").exists() {
                is_flat = false;
                break;
            }
        }
        if is_flat && !flat.is_empty() {
            return flat.join(&b'\n');
        }
        for item in items.iter().rev() {
            let role = item.get("role").bytes();
            if !role.is_empty() && role.as_ref() != b"user" {
                continue;
            }
            let content = item.get("content");
            if content.kind == Kind::String && !trim_space(&content.s).is_empty() {
                return trim_space(&content.s).to_vec();
            }
            if content.is_array() {
                let texts: Vec<Vec<u8>> = content
                    .array()
                    .iter()
                    .map(|p| trim_space(&p.get("text").bytes()).to_vec())
                    .filter(|t| !t.is_empty())
                    .collect();
                if !texts.is_empty() {
                    return texts.join(&b'\n');
                }
            }
            let text = trim_space(&item.get("text").bytes()).to_vec();
            if !text.is_empty() {
                return text;
            }
        }
    }
    trim_space(&root.get("instructions").bytes()).to_vec()
}

/// ExtractResponsesWebSearchAllowedDomains: the first web search tool with a
/// `filters.allowed_domains` array decides.
pub(crate) fn allowed_domains(root: &Res<'_>) -> Vec<Vec<u8>> {
    let tools = root.get("tools");
    if !tools.is_array() {
        return vec![];
    }
    for tool in tools.array() {
        if !is_web_search_tool_type(&tool.get("type").bytes()) {
            continue;
        }
        let domains = tool.get("filters.allowed_domains");
        if !domains.is_array() {
            continue;
        }
        return domains
            .array()
            .iter()
            .map(|d| trim_space(&d.bytes()).to_vec())
            .filter(|d| !d.is_empty())
            .collect();
    }
    vec![]
}

/// ExtractGroundingMetadata: direct or `response`-wrapped.
pub(crate) fn grounding_metadata<'a>(root: &Res<'a>) -> Res<'a> {
    let gm = root.get("candidates.0.groundingMetadata");
    if gm.exists() {
        return gm;
    }
    let gm = root.get("response.candidates.0.groundingMetadata");
    if gm.exists() {
        return gm;
    }
    Res::default()
}

/// ExtractGroundingQueries.
pub(crate) fn grounding_queries(gm: &Res<'_>) -> Vec<Vec<u8>> {
    let queries = gm.get("webSearchQueries");
    if !queries.is_array() {
        return vec![];
    }
    queries
        .array()
        .iter()
        .map(|q| trim_space(&q.bytes()).to_vec())
        .filter(|q| !q.is_empty())
        .collect()
}

/// ExtractGroundingSources: one `url` source per distinct chunk URI.
pub(crate) fn grounding_sources(gm: &Res<'_>) -> Vec<Vec<u8>> {
    let mut seen = HashSet::new();
    let mut sources = vec![];
    for chunk in gm.get("groundingChunks").array() {
        let uri = trim_space(&chunk.get("web.uri").bytes()).to_vec();
        if uri.is_empty() || !seen.insert(uri.clone()) {
            continue;
        }
        let mut src = br#"{"type":"url","url":""}"#.to_vec();
        gj::set_str(&mut src, "url", &uri);
        sources.push(src);
    }
    sources
}

/// BuildResponsesWebSearchCallItem.
pub(crate) fn web_search_call_item(id: &[u8], query: &[u8], queries: &[Vec<u8>], sources: &[Vec<u8>]) -> Vec<u8> {
    let mut item =
        br#"{"id":"","type":"web_search_call","status":"completed","action":{"type":"search","query":""}}"#.to_vec();
    gj::set_str(&mut item, "id", id);
    gj::set_str(&mut item, "action.query", query);
    if !queries.is_empty() {
        gj::set_strs(&mut item, "action.queries", queries);
    }
    if !sources.is_empty() {
        gj::set_raw(&mut item, "action.sources", gj::join(sources));
    }
    item
}

/// HasValidWebGrounding: a non-blank query or a chunk with a non-blank URI.
pub(crate) fn has_valid_web_grounding(gm: &Res<'_>) -> bool {
    if !gm.exists() {
        return false;
    }
    let queries = gm.get("webSearchQueries");
    if queries.is_array() && queries.array().iter().any(|q| !trim_space(&q.bytes()).is_empty()) {
        return true;
    }
    let chunks = gm.get("groundingChunks");
    chunks.is_array()
        && chunks
            .array()
            .iter()
            .any(|c| !trim_space(&c.get("web.uri").bytes()).is_empty())
}
