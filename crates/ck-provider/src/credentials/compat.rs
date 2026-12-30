//! OpenAI compatible providers and their key entries.

use super::*;

/// Lowercased names of the enabled `openai-compatibility` entries that
/// `SanitizeOpenAICompatibility` keeps (a base URL is required).
pub fn openai_compat_names(cfg: &Config) -> Vec<String> {
    groups(cfg, "openai-compatibility")
        .iter()
        .filter_map(Value::as_mapping)
        .filter(|g| !text(g.get("base-url")).trim().is_empty() && !boolean(g.get("disabled")).unwrap_or(false))
        .map(|g| text(g.get("name")).trim().go_lower())
        .filter(|name| !name.is_empty())
        .collect()
}

pub(super) fn openai_compat(cfg: &Config, ids: &mut Ids, out: &mut Vec<(Credential, Option<KeyLocation>)>) {
    const FAMILY: &str = "openai-compatibility";
    let mut index = 0;
    for (group_index, group) in groups(cfg, FAMILY).iter().enumerate() {
        let Some(g) = group.as_mapping() else { continue };
        let base = normalize_base_url(FAMILY, &text(g.get("base-url")));
        if base.is_empty() {
            continue; // SanitizeOpenAICompatibility
        }
        let i = index;
        index += 1;
        if boolean(g.get("disabled")).unwrap_or(false) {
            continue;
        }
        let name = text(g.get("name")).trim().to_owned();
        let provider_name = if name.is_empty() {
            "openai-compatibility".to_owned()
        } else {
            name.go_lower()
        };
        let provider = openai_compat_provider(&provider_name);
        let group_key = group_key(g, i);
        let models: Vec<(String, String)> = g
            .get("models")
            .and_then(Value::as_sequence)
            .into_iter()
            .flatten()
            .map(|m| (text(m.get("name")), text(m.get("alias"))))
            .collect();
        let group_raw_models = raw_models(g.get("models"));
        let kind = format!("openai-compatibility:{provider_name}");
        let entries: Vec<&Value> = g
            .get("keys")
            .and_then(Value::as_sequence)
            .into_iter()
            .flatten()
            .collect();
        let mut push = |key_index, entry: Option<&Value>| {
            let key = entry.map(|e| text(e.get("api-key"))).unwrap_or_default();
            let key = key.trim();
            let proxy = entry.map(|e| text(e.get("proxy-url"))).unwrap_or_default();
            let proxy = proxy.trim();
            let parts: Vec<&str> = if entry.is_some() {
                vec![key, &base, proxy]
            } else {
                vec![&base]
            };
            let mut k = Key {
                proxy_url: proxy.to_owned(),
                weight: entry.and_then(|e| int(e.get("weight"))),
                ..group_key.clone()
            };
            k.headers = group_key.headers.clone();
            let mut d = base_draft(ids, &kind, &provider_name, &k, &parts);
            d.attrs.insert("base_url".into(), base.clone());
            d.attrs.insert("compat_name".into(), name.clone());
            d.attrs.insert("provider_key".into(), provider.clone());
            if !key.is_empty() {
                d.attrs.insert("api_key".into(), key.into());
            }
            (d.provider, d.label, d.section) = (provider.clone(), name.clone(), "openai-compatibility");
            out.push((
                d.finish(None, &models, &group_raw_models),
                Some(KeyLocation {
                    family: FAMILY,
                    group: group_index,
                    key: key_index,
                }),
            ));
        };
        if entries.is_empty() {
            push(0, None);
        }
        for (i, entry) in entries.into_iter().enumerate() {
            push(i, Some(entry));
        }
    }
}

fn group_key(g: &serde_yaml_ng::Mapping, index: usize) -> Key {
    Key {
        index,
        priority: int(g.get("priority")).unwrap_or(0),
        prefix: normalize_prefix(&text(g.get("prefix"))),
        headers: headers(g.get("headers")),
        disable_cooling: boolean(g.get("disable-cooling")),
        request_retry: int(g.get("request-retry")),
        rules: g
            .get("request-scoped-errors")
            .and_then(Value::as_sequence)
            .cloned()
            .unwrap_or_default(),
        ..Key::default()
    }
}

/// One sanitized `api-keys.<family>` entry (Go `cfg.GeminiKey[i]`, `cfg.CodexKey[i]`,
/// ...), as `LoadConfig` leaves it. `index` is its position, which config-backed
/// credentials carry as the `config_index` attribute.
#[derive(Clone, PartialEq)]
pub struct ApiKeyEntry {
    pub index: usize,
    pub api_key: String,
    pub base_url: String,
    pub prefix: String,
    pub proxy_url: String,
    pub headers: BTreeMap<String, String>,
    pub excluded_models: Vec<String>,
    /// The entry's `models` as configured (config field names, every field).
    pub models: std::sync::Arc<[Json]>,
}

impl std::fmt::Debug for ApiKeyEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiKeyEntry")
            .field("index", &self.index)
            .field("api_key", &crate::redact::MASK)
            .field("base_url", &crate::redact::url(&self.base_url))
            .field("prefix", &self.prefix)
            .field("proxy_url", &crate::redact::url(&self.proxy_url))
            .field("headers", &crate::redact::MASK)
            .field("excluded_models", &self.excluded_models)
            .field("models", &self.models)
            .finish()
    }
}

/// The sanitized entries of one family, index-aligned with `config_index`.
/// `family` is the section under `api-keys`: `gemini`, `interactions`, `vertex`,
/// `claude`, `codex`, `xai` or `meta` (OpenAI compatibility has its own shape).
pub fn api_key_entries(cfg: &Config, family: &str) -> Vec<ApiKeyEntry> {
    if !matches!(
        family,
        "gemini" | "interactions" | "vertex" | "claude" | "codex" | "xai" | "meta"
    ) {
        return Vec::new();
    }
    sanitized(cfg, family)
        .into_iter()
        .map(|k| ApiKeyEntry {
            index: k.index,
            api_key: k.api_key,
            base_url: k.base_url,
            prefix: k.prefix,
            proxy_url: k.proxy_url,
            headers: k.headers,
            excluded_models: k.excluded,
            models: k.raw_models.into(),
        })
        .collect()
}

/// Go `resolveAPIKeyConfig` (sdk/cliproxy/auth/conductor_models.go): the entry a
/// credential binds to. A config-backed credential takes the entry at its
/// `config_index` when that entry still matches its key and base URL; otherwise the
/// first entry matching credentials, prefix and proxy, then credentials alone, then
/// the key alone. Comparisons are trimmed and case-insensitive like Go's.
pub fn resolve_api_key_entry<'a>(entries: &'a [ApiKeyEntry], c: &Credential) -> Option<&'a ApiKeyEntry> {
    let attr = |k: &str| c.attributes.get(k).map(|v| v.trim()).unwrap_or_default();
    let fold = |a: &str, b: &str| a.trim().go_eq_fold(b.trim());
    let (key, base) = (attr("api_key"), attr("base_url"));
    let matches = |e: &ApiKeyEntry| {
        let (k, b) = (e.api_key.trim(), e.base_url.trim());
        if !key.is_empty() && !base.is_empty() {
            fold(k, key) && fold(b, base)
        } else if !key.is_empty() {
            fold(k, key) && (b.is_empty() || fold(b, base))
        } else {
            !base.is_empty() && fold(b, base)
        }
    };
    if matches!(c.source, Source::Config { .. })
        && let Ok(i) = attr("config_index").parse::<usize>()
        && let Some(entry) = entries.get(i).filter(|e| matches(e))
    {
        return Some(entry);
    }
    let (prefix, proxy) = (attr("prefix"), attr("proxy_url"));
    entries
        .iter()
        .find(|e| matches(e) && fold(&e.prefix, prefix) && fold(&e.proxy_url, proxy))
        .or_else(|| entries.iter().find(|e| matches(e)))
        .or_else(|| entries.iter().find(|e| !key.is_empty() && fold(&e.api_key, key)))
}

/// A `models` YAML sequence as JSON entries (mappings only).
pub(super) fn raw_models(v: Option<&Value>) -> Vec<Json> {
    v.and_then(Value::as_sequence)
        .into_iter()
        .flatten()
        .filter(|m| m.is_mapping())
        .filter_map(|m| serde_json::to_value(m).ok())
        .collect()
}
