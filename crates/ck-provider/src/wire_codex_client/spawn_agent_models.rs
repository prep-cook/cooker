//! The model list written into the spawn_agent tool description.

use super::*;

// ------------------------------------------------------------------- spawn-agent models

/// One model the proxy serves, as Go's `GetAvailableModels("openai")` lists it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AvailableModel {
    pub id: String,
    pub display_name: String,
    pub description: String,
}

/// What the model registry knows about a model (Go `LookupModelInfo`).
#[derive(Debug, Clone, Default)]
pub struct ModelFacts {
    pub description: String,
    pub thinking_levels: Vec<String>,
}

#[derive(Debug, Clone, Default)]
struct SpawnModel {
    id: String,
    description: String,
    efforts: Vec<String>,
    default_effort: String,
    tiers: Vec<String>,
    priority: i64,
    display_name: String,
}

fn catalog_string(model: &Res<'_>, key: &str) -> String {
    let v = model.get(key);
    if v.kind == Kind::String {
        text(&v)
    } else {
        String::new()
    }
}

/// `mapInt`: a JSON number truncated to an integer, else 0.
fn catalog_int(model: &Res<'_>, key: &str) -> i64 {
    let v = model.get(key);
    if v.kind == Kind::Number { v.num as i64 } else { 0 }
}

fn normalize_effort(effort: &str) -> String {
    let effort = effort.trim().go_lower();
    match effort.as_str() {
        "none" | "low" | "medium" | "high" | "xhigh" | "max" | "ultra" => effort,
        _ => String::new(),
    }
}

/// `codexSpawnAgentModelFromMetadata`.
fn from_template(id: &str, template: &Res<'_>) -> SpawnModel {
    let mut efforts = Vec::new();
    let levels = template.get("supported_reasoning_levels");
    if levels.is_array() {
        for level in levels.array() {
            let effort = if level.is_object() {
                normalize_effort(&catalog_string(&level, "effort"))
            } else {
                String::new()
            };
            if !effort.is_empty() {
                efforts.push(effort);
            }
        }
    }
    let mut default_effort = String::new();
    if !efforts.is_empty() {
        default_effort = normalize_effort(&catalog_string(template, "default_reasoning_level"));
        if !efforts.contains(&default_effort) {
            default_effort = efforts[0].clone();
        }
    }
    let mut tiers: Vec<String> = Vec::new();
    let raw_tiers = template.get("service_tiers");
    if raw_tiers.is_array() {
        for tier in raw_tiers.array() {
            let id = if tier.is_object() {
                catalog_string(&tier, "id")
            } else {
                String::new()
            };
            if !id.is_empty() && !tiers.contains(&id) {
                tiers.push(id);
            }
        }
    }
    SpawnModel {
        id: id.to_owned(),
        description: catalog_string(template, "description"),
        efforts,
        default_effort,
        tiers,
        priority: catalog_int(template, "priority"),
        display_name: catalog_string(template, "display_name"),
    }
}

/// `codexSpawnAgentModelsFromTemplates` over the current catalog: catalog models by
/// priority, then other served models by display name with the default template's
/// reasoning efforts (or the registry's thinking levels) and no service tiers.
fn spawn_models(available: &[AvailableModel], lookup: &dyn Fn(&str) -> Option<ModelFacts>) -> Vec<SpawnModel> {
    let (raw, _) = crate::registry::codex_client_models::snapshot();
    let catalog = gj::get(raw.as_slice(), "models");
    let mut templates: HashMap<String, Res<'_>> = HashMap::new();
    let mut default_template = None;
    if catalog.is_array() {
        for model in catalog.array() {
            if !model.is_object() {
                continue;
            }
            let slug = catalog_string(&model, "slug");
            if !slug.is_empty() {
                // `gpt-5.5`, else the catalog's first model (e240bd84).
                if default_template.is_none() || slug == "gpt-5.5" {
                    default_template = Some(model.clone());
                }
                templates.insert(slug, model);
            }
        }
    }
    let Some(default_template) = default_template.as_ref() else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let (mut from_catalog, mut synthesized) = (Vec::new(), Vec::new());
    for model in available {
        let id = model.id.trim();
        if id.is_empty() || !seen.insert(id.to_owned()) {
            continue;
        }
        if let Some(template) = templates.get(id) {
            from_catalog.push(from_template(id, template));
            continue;
        }
        let mut profile = from_template(id, default_template);
        profile.description = model.description.trim().to_owned();
        profile.display_name = model.display_name.trim().to_owned();
        if profile.display_name.is_empty() {
            profile.display_name = id.to_owned();
        }
        if let Some(facts) = lookup(id) {
            if !facts.description.trim().is_empty() {
                profile.description = facts.description.trim().to_owned();
            }
            apply_thinking(&mut profile, &facts.thinking_levels);
        }
        if profile.description.is_empty() {
            profile.description = id.to_owned();
        }
        profile.tiers.clear();
        synthesized.push(profile);
    }
    from_catalog.sort_by(|a, b| a.priority.cmp(&b.priority).then_with(|| a.id.cmp(&b.id)));
    synthesized.sort_by(|a, b| {
        a.display_name
            .go_lower()
            .cmp(&b.display_name.go_lower())
            .then_with(|| a.id.cmp(&b.id))
    });
    from_catalog.extend(synthesized);
    from_catalog
}

/// `applyCodexSpawnAgentThinking`: the registry's discrete levels, defaulting to
/// medium, else the first non-`none` level.
fn apply_thinking(profile: &mut SpawnModel, levels: &[String]) {
    let mut efforts = Vec::new();
    let (mut default_effort, mut first) = (String::new(), String::new());
    for raw in levels {
        let effort = normalize_effort(raw);
        if effort.is_empty() {
            continue;
        }
        if first.is_empty() {
            first.clone_from(&effort);
        }
        if (default_effort.is_empty() && effort != "none") || effort == "medium" {
            default_effort.clone_from(&effort);
        }
        efforts.push(effort);
    }
    if efforts.is_empty() {
        return;
    }
    if default_effort.is_empty() {
        default_effort = first;
    }
    profile.efforts = efforts;
    profile.default_effort = default_effort;
}

fn fields(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `formatCodexSpawnAgentModels`.
fn format_models(models: &[SpawnModel]) -> String {
    let mut list = String::new();
    for model in models {
        let id = fields(&model.id);
        if id.is_empty() {
            continue;
        }
        list.push_str("- ");
        if id.contains('`') {
            list.push_str(&format!("`` {id} ``"));
        } else {
            list.push_str(&format!("`{id}`"));
        }
        list.push_str(": ");
        let mut details = false;
        let description = fields(&model.description);
        if !description.is_empty() {
            list.push_str(&description);
            if !matches!(description.as_bytes().last(), Some(b'.' | b'!' | b'?')) {
                list.push('.');
            }
            details = true;
        }
        if !model.efforts.is_empty() {
            if details {
                list.push(' ');
            }
            list.push_str("Reasoning efforts: ");
            for (index, effort) in model.efforts.iter().enumerate() {
                if index > 0 {
                    list.push_str(", ");
                }
                list.push_str(effort);
                if *effort == model.default_effort {
                    list.push_str(" (default)");
                }
            }
            list.push('.');
            details = true;
        }
        if !model.tiers.is_empty() {
            if details {
                list.push(' ');
            }
            list.push_str("Service tiers: ");
            list.push_str(&model.tiers.join(", "));
            list.push('.');
        }
        list.push('\n');
    }
    list.strip_suffix('\n').map(str::to_owned).unwrap_or(list)
}

/// The Markdown model list for `spawn_agent` descriptions, from `available` and the
/// registry `lookup`.
pub fn spawn_agent_models(available: &[AvailableModel], lookup: &dyn Fn(&str) -> Option<ModelFacts>) -> String {
    format_models(&spawn_models(available, lookup))
}

/// [`spawn_agent_models`] for the models the installed registry serves now.
// ponytail: Go caches the list per catalog revision and registry generation; it is
// rebuilt per request here, only when the optimization is on and a spawn_agent tool is
// present.
pub fn served_spawn_agent_models() -> String {
    let available: Vec<AvailableModel> = crate::registry::available_models()
        .into_iter()
        .map(|m| {
            let field = |k: &str| {
                m.raw
                    .get(k)
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            };
            AvailableModel {
                display_name: field("display_name"),
                description: field("description"),
                id: m.id,
            }
        })
        .collect();
    spawn_agent_models(&available, &registry_facts)
}

/// `registry.LookupModelInfo` as the facts the model list reads.
pub fn registry_facts(id: &str) -> Option<ModelFacts> {
    crate::registry::lookup_model(id, None).map(|m| ModelFacts {
        description: m
            .raw
            .get("description")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        thinking_levels: m.thinking.map(|t| t.levels).unwrap_or_default(),
    })
}

/// `replaceCodexSpawnAgentModels`: one model section, placed on the line that holds
/// "Spawns an agent" (or appended), replacing any earlier sections.
pub(super) fn replace_spawn_agent_models(description: &str, list: &str) -> String {
    if list.is_empty() {
        return description.to_owned();
    }
    let (cleaned, indent) = remove_model_sections(description);
    let section = format!("{indent}{MODELS_HEADING}\n{list}\n");
    if let Some(marker) = cleaned.find(DESCRIPTION_MARKER) {
        let line_start = cleaned[..marker].rfind('\n').map_or(0, |i| i + 1);
        return format!("{}{section}{}", &cleaned[..line_start], &cleaned[line_start..]);
    }
    let separator = if !cleaned.is_empty() && !cleaned.ends_with('\n') {
        "\n\n"
    } else {
        ""
    };
    format!("{cleaned}{separator}{}", section.strip_suffix('\n').unwrap_or(&section))
}

/// `removeCodexSpawnAgentModelSections`: drops every heading and its `- ` lines, and
/// returns the first heading's indentation.
fn remove_model_sections(description: &str) -> (String, String) {
    if !description.contains(MODELS_HEADING) {
        return (description.to_owned(), String::new());
    }
    let lines: Vec<&str> = description.split_inclusive('\n').collect();
    let (mut cleaned, mut indent) = (String::new(), String::new());
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        if line.trim() != MODELS_HEADING {
            cleaned.push_str(line);
            index += 1;
            continue;
        }
        if indent.is_empty()
            && let Some(at) = line.find(MODELS_HEADING).filter(|at| *at > 0)
        {
            indent = line[..at].to_owned();
        }
        index += 1;
        while index < lines.len() && lines[index].trim().starts_with("- ") {
            index += 1;
        }
    }
    (cleaned, indent)
}
