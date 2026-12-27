//! Model aliases, exclusions and prefixes.

use std::sync::LazyLock;

use super::*;

/// One OAuth alias (`oauth.model-alias.<channel>[]` or attributes `model_aliases`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct OAuthAlias {
    pub name: String,
    pub alias: String,
    pub fork: bool,
    pub display_name: String,
    pub force_mapping: bool,
}

/// Go `SanitizeOAuthModelAlias` for one channel.
fn sanitize_aliases(entries: Vec<OAuthAlias>) -> Vec<OAuthAlias> {
    let mut seen = std::collections::HashSet::new();
    entries
        .into_iter()
        .filter_map(|mut e| {
            e.name = e.name.trim().to_owned();
            e.alias = e.alias.trim().to_owned();
            e.display_name = e.display_name.trim().to_owned();
            (!e.name.is_empty()
                && !e.alias.is_empty()
                && !e.name.go_eq_fold(&e.alias)
                && seen.insert(e.alias.go_lower()))
            .then_some(e)
        })
        .collect()
}

/// OAuth aliases by lowercase channel.
type ChannelAliases = HashMap<String, Vec<OAuthAlias>>;

/// `oauth.model-alias`, sanitized. Every request reads it, so a configuration snapshot parses its
/// table once; one without a table takes no lock.
pub fn global_aliases(cfg: &Config) -> Arc<ChannelAliases> {
    static NONE: LazyLock<Arc<ChannelAliases>> = LazyLock::new(Arc::default);
    match cfg
        .document
        .get("oauth")
        .and_then(|o| o.get("model-alias"))
        .and_then(serde_yaml_ng::Value::as_mapping)
    {
        Some(map) => cfg.derived(|_| channel_aliases(map)),
        None => NONE.clone(),
    }
}

fn channel_aliases(map: &serde_yaml_ng::Mapping) -> ChannelAliases {
    let mut out = HashMap::new();
    for (channel, list) in map {
        let channel = channel.as_str().unwrap_or_default().trim().go_lower();
        let entries: Vec<OAuthAlias> = serde_yaml_ng::from_value(list.clone()).unwrap_or_default();
        let clean = sanitize_aliases(entries);
        if !channel.is_empty() && !clean.is_empty() {
            out.insert(channel, clean);
        }
    }
    out
}

pub(super) fn attribute_aliases(c: &Credential) -> Vec<OAuthAlias> {
    c.attributes
        .get("model_aliases")
        .and_then(|raw| serde_json::from_str::<Vec<Value>>(raw).ok())
        .map(|items| {
            sanitize_aliases(
                items
                    .into_iter()
                    .filter_map(|v| {
                        let mut v = v;
                        if let Value::Object(m) = &mut v {
                            for key in ["display_name", "force_mapping"] {
                                if let Some(x) = m.remove(key) {
                                    m.entry(key.replace('_', "-")).or_insert(x);
                                }
                            }
                        }
                        serde_json::from_value(v).ok()
                    })
                    .collect(),
            )
        })
        .unwrap_or_default()
}

/// `OAuthModelAliasChannel`: API keys and Gemini keys have none.
pub(super) fn alias_channel(c: &Credential) -> Option<String> {
    if is_api_key(c) {
        return None;
    }
    match c.provider.trim().go_lower().as_str() {
        "gemini" | "" => None,
        other => Some(other.to_owned()),
    }
}

pub(super) fn oauth_aliases_for(cfg_aliases: &ChannelAliases, c: &Credential) -> Vec<OAuthAlias> {
    let Some(channel) = alias_channel(c) else {
        return Vec::new();
    };
    let mut out = attribute_aliases(c);
    let mut seen: std::collections::HashSet<String> = out.iter().map(|a| a.alias.go_lower()).collect();
    for entry in cfg_aliases.get(&channel).into_iter().flatten() {
        if seen.insert(entry.alias.go_lower()) {
            out.push(entry.clone());
        }
    }
    out
}

pub(super) fn excluded_for(cfg: &Config, c: &Credential) -> Vec<String> {
    if let Some(list) = c.attributes.get("excluded_models").filter(|v| !v.trim().is_empty()) {
        return list.split(',').map(str::to_owned).collect();
    }
    if is_api_key(c) {
        return Vec::new();
    }
    crate::credentials::oauth_excluded(cfg)
        .remove(&c.provider.trim().go_lower())
        .unwrap_or_default()
}

/// Go `applyExcludedModels`: patterns and model IDs both go through `strings.ToLower`.
pub(super) fn apply_excluded(models: Vec<Spec>, excluded: &[String]) -> Vec<Spec> {
    let patterns: Vec<String> = excluded
        .iter()
        .map(|p| p.trim().go_lower())
        .filter(|p| !p.is_empty())
        .collect();
    if patterns.is_empty() {
        return models;
    }
    models
        .into_iter()
        .filter(|m| {
            let id = m.id.trim().go_lower();
            !patterns.iter().any(|p| wildcard(p, &id))
        })
        .collect()
}

/// Go `applyOAuthModelAliasEntries`: aliases replace their source model unless an
/// entry is a fork, which keeps both.
pub(super) fn apply_aliases(aliases: &[OAuthAlias], models: Vec<Spec>) -> Vec<Spec> {
    let mut forward: HashMap<String, Vec<&OAuthAlias>> = HashMap::new();
    for a in aliases {
        forward.entry(a.name.go_lower()).or_default().push(a);
    }
    if forward.is_empty() {
        return models;
    }
    let mut out = Vec::with_capacity(models.len());
    let mut seen = std::collections::HashSet::new();
    for model in models {
        let id = model.id.trim().to_owned();
        if id.is_empty() {
            continue;
        }
        let key = id.go_lower();
        let Some(entries) = forward.get(&key) else {
            if seen.insert(key) {
                out.push(model);
            }
            continue;
        };
        let keep_original = entries.iter().any(|e| e.fork);
        if keep_original && seen.insert(key.clone()) {
            out.push(model.clone());
        }
        let mut added = false;
        for entry in entries {
            let mapped = entry.alias.trim();
            if mapped.is_empty() || mapped.go_eq_fold(&id) || !seen.insert(mapped.go_lower()) {
                continue;
            }
            let mut clone = model.clone();
            clone.id = mapped.to_owned();
            if clone.metadata_model_id.is_empty() {
                clone.metadata_model_id = id.clone();
            }
            if !entry.display_name.is_empty() {
                clone.display_name = entry.display_name.clone();
            }
            if !clone.name.is_empty() {
                clone.name = rewrite_name(&clone.name, &id, mapped);
            }
            out.push(clone);
            added = true;
        }
        if !keep_original && !added && seen.insert(key) {
            out.push(model);
        }
    }
    out
}

fn rewrite_name(name: &str, old: &str, new: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() || old.go_eq_fold(new) {
        return name.to_owned();
    }
    if trimmed.go_eq_fold(old) {
        return new.to_owned();
    }
    if let Some(prefix) = trimmed.strip_suffix(old).filter(|p| p.ends_with('/')) {
        return format!("{prefix}{new}");
    }
    if trimmed == format!("models/{old}") {
        return format!("models/{new}");
    }
    name.to_owned()
}

/// Go `applyModelPrefixes`.
pub(super) fn apply_prefix(models: Vec<Spec>, prefix: &str, force: bool) -> Vec<Spec> {
    if prefix.is_empty() {
        return models;
    }
    let mut out = Vec::with_capacity(models.len() * 2);
    let mut seen = std::collections::HashSet::new();
    for model in models {
        let base = model.id.trim().to_owned();
        if base.is_empty() {
            continue;
        }
        let mut clone = model.clone();
        if (!force || prefix == base) && seen.insert(base.clone()) {
            out.push(model);
        }
        clone.id = format!("{prefix}/{base}");
        if clone.metadata_model_id.is_empty() {
            clone.metadata_model_id = base;
        }
        if seen.insert(clone.id.clone()) {
            out.push(clone);
        }
    }
    out
}
