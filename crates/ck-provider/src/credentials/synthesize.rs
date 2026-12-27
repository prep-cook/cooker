//! Building credentials from the configured keys.

use super::*;

/// Go `ExtractExcludedModelsFromMetadata`: a credential file's own excluded models from
/// `excluded_models`, else the `excluded-models` alias. A string is split on commas; an
/// array keeps its string entries. Any other type, or a non-string entry, also returns
/// the error a write entry point rejects (the valid entries are still returned).
pub fn excluded_models_from_metadata(meta: &Map<String, Json>) -> (Vec<String>, Option<String>) {
    let (key, raw) = match meta.get("excluded_models") {
        Some(raw) => ("excluded_models", raw),
        None => match meta.get("excluded-models") {
            Some(raw) => ("excluded-models", raw),
            None => return (Vec::new(), None),
        },
    };
    let mut invalid = None;
    let entries: Vec<&str> = match raw {
        Json::Null => return (Vec::new(), None),
        Json::String(s) => s.split(',').collect(),
        Json::Array(items) => items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                if item.is_string() {
                    return item.as_str();
                }
                invalid
                    .get_or_insert_with(|| format!("metadata {key}[{index}] must be a string, got {}", go_type(item)));
                None
            })
            .collect(),
        other => {
            let error = format!("metadata {key} must be a string array, got {}", go_type(other));
            return (Vec::new(), Some(error));
        }
    };
    let rules = entries
        .into_iter()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    (rules, invalid)
}

/// Go's `%T` of a decoded JSON value.
fn go_type(value: &Json) -> &'static str {
    match value {
        Json::Null => "<nil>",
        Json::Bool(_) => "bool",
        Json::Number(_) => "float64",
        Json::String(_) => "string",
        Json::Array(_) => "[]interface {}",
        Json::Object(_) => "map[string]interface {}",
    }
}

/// Go `ApplyAuthExcludedModelsMeta`: lowercase de-duplicated sorted union.
pub(super) fn excluded_union(lists: &[&[String]]) -> Vec<String> {
    let mut set: Vec<String> = lists
        .iter()
        .flat_map(|l| l.iter())
        .map(|m| m.trim().go_lower())
        .filter(|m| !m.is_empty())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    set.sort();
    set
}

fn rules_json(rules: &[Value]) -> Json {
    // Field order and omitempty follow Go's RequestScopedErrorRule JSON tags.
    Json::Array(
        rules
            .iter()
            .map(|r| {
                let mut out = Map::new();
                if let Some(status) = int(r.get("status")).filter(|s| *s != 0) {
                    out.insert("status".into(), status.into());
                }
                for key in ["match", "match-regexr"] {
                    let list = strings(r.get(key));
                    if !list.is_empty() {
                        out.insert(key.into(), list.into());
                    }
                }
                let action = text(r.get("action"));
                if !action.is_empty() {
                    out.insert("action".into(), action.into());
                }
                Json::Object(out)
            })
            .collect(),
    )
}

pub(super) struct Draft {
    pub(super) origin: (usize, usize),
    pub(super) id: String,
    pub(super) provider: String,
    pub(super) label: String,
    pub(super) section: &'static str,
    pub(super) index: usize,
    pub(super) prefix: String,
    pub(super) proxy_url: String,
    pub(super) attrs: BTreeMap<String, String>,
    pub(super) meta: Map<String, Json>,
}

impl Draft {
    pub(super) fn finish(
        mut self,
        excluded: Option<&[String]>,
        models: &[(String, String)],
        raw_models: &[Json],
    ) -> Credential {
        if let Some(list) = excluded {
            let combined = excluded_union(&[list]);
            if !combined.is_empty() {
                self.attrs.insert("excluded_models".into(), combined.join(","));
                self.meta.insert("excluded_models".into(), combined.into());
            }
            self.attrs.insert("auth_kind".into(), "apikey".into());
        }
        let aliases: Vec<Json> = models
            .iter()
            .filter(|(n, a)| !n.trim().is_empty() && !a.trim().is_empty())
            .map(|(n, a)| serde_json::json!({"name": n.trim(), "alias": a.trim()}))
            .collect();
        if !aliases.is_empty() {
            self.meta.insert("model_aliases".into(), aliases.into());
        }
        // Go's registry reads the entry's whole `models` list from config by index
        // (name-only entries register under their name).
        if !raw_models.is_empty() {
            self.meta.insert("models".into(), raw_models.to_vec().into());
        }
        if !self.prefix.is_empty() {
            self.attrs.insert("prefix".into(), self.prefix);
        }
        if !self.proxy_url.is_empty() {
            self.attrs.insert("proxy_url".into(), self.proxy_url);
        }
        Credential {
            id: self.id,
            provider: self.provider,
            source: Source::Config {
                section: self.section.into(),
                index: self.index,
            },
            disabled: false,
            label: self.label,
            attributes: self.attrs,
            metadata: self.meta,
            revision: 0,
        }
    }
}

pub(super) fn base_draft(ids: &mut Ids, kind: &str, source: &str, k: &Key, parts: &[&str]) -> Draft {
    let (id, token) = ids.next(kind, parts);
    let mut attrs = BTreeMap::new();
    attrs.insert("source".into(), format!("config:{source}[{token}]"));
    attrs.insert("config_index".into(), k.index.to_string());
    let mut meta = Map::new();
    if let Some(v) = k.disable_cooling {
        meta.insert("disable_cooling".into(), v.into());
    }
    if let Some(v) = k.request_retry.filter(|v| *v >= 0) {
        meta.insert("request_retry".into(), v.into());
    }
    if !k.rules.is_empty() {
        meta.insert("request_scoped_errors".into(), rules_json(&k.rules));
    }
    if k.priority != 0 {
        attrs.insert("priority".into(), k.priority.to_string());
    }
    if let Some(w) = k.weight {
        attrs.insert("weight".into(), w.max(0).to_string());
    }
    for (name, value) in &k.headers {
        attrs.insert(format!("header:{name}"), value.clone());
    }
    Draft {
        origin: k.origin,
        id,
        provider: String::new(),
        label: String::new(),
        section: "",
        index: k.index,
        prefix: k.prefix.trim().to_owned(),
        proxy_url: k.proxy_url.trim().to_owned(),
        attrs,
        meta,
    }
}

/// Go `util.OpenAICompatibleProviderKey`.
pub fn openai_compat_provider(name: &str) -> String {
    let name = name.trim().go_lower();
    if name.is_empty() {
        "openai-compatibility".into()
    } else if name == "openai-compatibility" || name.starts_with("openai-compatible-") {
        name
    } else {
        format!("openai-compatible-{name}")
    }
}

/// Config-backed API-key credentials in Go's synthesis order. Weight bounds are
/// already enforced by config validation.
pub fn from_config(cfg: &Config) -> Vec<Credential> {
    synthesize(cfg).into_iter().map(|(c, _)| c).collect()
}

/// Where a config-backed credential's key lives in the v8 document:
/// `api-keys.<family>[group].keys[key]`. `None` for OpenAI-compatibility entries
/// (Go cannot toggle them per key either) and unknown IDs.
pub fn config_key_location(cfg: &Config, id: &str) -> Option<KeyLocation> {
    synthesize(cfg)
        .into_iter()
        .find(|(c, _)| c.id == id)
        .and_then(|(_, origin)| origin)
}

/// The `name` of the `api-keys` entry each config-backed credential comes from, by
/// credential ID, for cooker provider selectors (`routing.providers`). Entries
/// without a name are absent.
pub fn entry_names(cfg: &Config) -> std::collections::HashMap<String, String> {
    synthesize(cfg)
        .into_iter()
        .filter_map(|(c, origin)| {
            let name = match origin {
                Some(o) => text(groups(cfg, o.family).get(o.group)?.get("name")),
                None => c.attributes.get("compat_name")?.clone(),
            };
            let name = name.trim();
            (!name.is_empty()).then(|| (c.id, name.to_owned()))
        })
        .collect()
}

/// Position of a config API key: `api-keys.<family>[group].keys[key]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyLocation {
    pub family: &'static str,
    pub group: usize,
    pub key: usize,
}

/// Credentials with where their key lives, in Go's synthesis order.
type Synthesized = Vec<(Credential, Option<KeyLocation>)>;

/// [`from_config`] with where each credential's key lives, `None` as
/// [`config_key_location`] says.
pub fn synthesize(cfg: &Config) -> Vec<(Credential, Option<KeyLocation>)> {
    let mut ids = Ids::default();
    let mut out = Synthesized::new();
    gemini_keys(cfg, &mut ids, &mut out);
    claude_keys(cfg, &mut ids, &mut out);
    openai_style_keys(cfg, &mut ids, &mut out);
    out.extend(openai_compat(cfg, &mut ids).into_iter().map(|c| (c, None)));
    vertex_keys(cfg, &mut ids, &mut out);
    out
}

/// The Gemini and Interactions keys.
fn gemini_keys(cfg: &Config, ids: &mut Ids, out: &mut Synthesized) {
    for (family, kind, source, label, provider, section) in [
        (
            "gemini",
            "gemini:apikey",
            "gemini",
            "gemini-apikey",
            "gemini",
            "gemini-api-key",
        ),
        (
            "interactions",
            "gemini-interactions:apikey",
            "interactions",
            "interactions-apikey",
            "gemini-interactions",
            "interactions-api-key",
        ),
    ] {
        for k in sanitized(cfg, family) {
            let headers = sorted_headers(&k.headers);
            let parts = [&*k.api_key, &k.base_url, &k.proxy_url, &k.prefix, &headers];
            let mut d = base_draft(ids, kind, source, &k, &parts);
            if !k.api_key.trim().is_empty() {
                d.attrs.insert("api_key".into(), k.api_key.trim().into());
            }
            if !k.base_url.trim().is_empty() {
                d.attrs.insert("base_url".into(), k.base_url.trim().into());
            }
            (d.provider, d.label, d.section) = (provider.into(), label.into(), section);
            let origin = Some(KeyLocation {
                family,
                group: d.origin.0,
                key: d.origin.1,
            });
            out.push((d.finish(Some(&k.excluded), &k.models, &k.raw_models), origin));
        }
    }
}

/// The Claude keys; an entry with neither a key nor a base URL is skipped.
fn claude_keys(cfg: &Config, ids: &mut Ids, out: &mut Synthesized) {
    for k in sanitized(cfg, "claude") {
        let (key, base) = (k.api_key.trim(), k.base_url.trim());
        if key.is_empty() && base.is_empty() {
            continue;
        }
        let headers = sorted_headers(&k.headers);
        let mut d = base_draft(
            ids,
            "claude:apikey",
            "claude",
            &k,
            &[key, base, &k.proxy_url, &k.prefix, &headers],
        );
        if !key.is_empty() {
            d.attrs.insert("api_key".into(), key.into());
        }
        if !base.is_empty() {
            d.attrs.insert("base_url".into(), base.into());
        }
        if k.rebuild_mid_system_message {
            d.attrs.insert("rebuild_mid_system_message".into(), "true".into());
        }
        if k.native_tool_search {
            d.attrs.insert("native_tool_search".into(), "true".into());
        }
        let profile = k.fingerprint_profile.trim().go_lower();
        if !profile.is_empty() {
            d.attrs.insert("fingerprint_profile".into(), profile);
        }
        (d.provider, d.label, d.section) = ("claude".into(), "claude-apikey".into(), "claude-api-key");
        let origin = Some(KeyLocation {
            family: "claude",
            group: d.origin.0,
            key: d.origin.1,
        });
        out.push((d.finish(Some(&k.excluded), &k.models, &k.raw_models), origin));
    }
}

/// The Codex, xAI and Meta keys.
fn openai_style_keys(cfg: &Config, ids: &mut Ids, out: &mut Synthesized) {
    for (family, section) in [
        ("codex", "codex-api-key"),
        ("xai", "xai-api-key"),
        ("meta", "meta-api-key"),
    ] {
        for k in sanitized(cfg, family) {
            let (key, base) = (k.api_key.trim(), k.base_url.trim());
            if key.is_empty() && base.is_empty() {
                continue;
            }
            let headers = sorted_headers(&k.headers);
            let mut d = base_draft(
                ids,
                &format!("{family}:apikey"),
                family,
                &k,
                &[key, base, &k.proxy_url, &k.prefix, &headers],
            );
            if !key.is_empty() {
                d.attrs.insert("api_key".into(), key.into());
            }
            if !base.is_empty() {
                d.attrs.insert("base_url".into(), base.into());
            }
            if k.websockets {
                d.attrs.insert("websockets".into(), "true".into());
            }
            if family == "xai"
                && let Some(group) = groups(cfg, family).get(k.origin.0).and_then(Value::as_mapping)
                && !ck_config::entry_native_continuation(group)
            {
                d.attrs.insert("native_continuation_disabled".into(), "true".into());
            }
            if family == "codex" && k.alpha_search {
                d.attrs.insert("codex_alpha_search".into(), "true".into());
            }
            if family == "codex"
                && let Some(v) = k.disable_codex_cloaking
            {
                d.attrs.insert("codex_disable_cloaking".into(), v.to_string());
            }
            (d.provider, d.label, d.section) = (family.into(), format!("{family}-apikey"), section);
            let origin = Some(KeyLocation {
                family,
                group: d.origin.0,
                key: d.origin.1,
            });
            out.push((d.finish(Some(&k.excluded), &k.models, &k.raw_models), origin));
        }
    }
}

/// The Vertex keys, which build their own draft.
fn vertex_keys(cfg: &Config, ids: &mut Ids, out: &mut Synthesized) {
    for k in sanitized(cfg, "vertex") {
        let (key, base) = (k.api_key.trim(), k.base_url.trim());
        let (id, token) = ids.next("vertex:apikey", &[key, base, &k.proxy_url]);
        let mut attrs = BTreeMap::new();
        attrs.insert("source".into(), format!("config:vertex-apikey[{token}]"));
        attrs.insert("base_url".into(), base.into());
        attrs.insert("provider_key".into(), "vertex".into());
        attrs.insert("config_index".into(), k.index.to_string());
        if k.priority != 0 {
            attrs.insert("priority".into(), k.priority.to_string());
        }
        if let Some(w) = k.weight {
            attrs.insert("weight".into(), w.max(0).to_string());
        }
        if !key.is_empty() {
            attrs.insert("api_key".into(), key.into());
        }
        if k.interactions {
            attrs.insert("interactions".into(), "true".into());
        }
        for (name, value) in &k.headers {
            attrs.insert(format!("header:{name}"), value.clone());
        }
        let mut meta = Map::new();
        if let Some(v) = k.disable_cooling {
            meta.insert("disable_cooling".into(), v.into());
        }
        if let Some(v) = k.request_retry.filter(|v| *v >= 0) {
            meta.insert("request_retry".into(), v.into());
        }
        let d = Draft {
            origin: k.origin,
            id,
            provider: "vertex".into(),
            label: "vertex-apikey".into(),
            section: "vertex-api-key",
            index: k.index,
            prefix: k.prefix.trim().into(),
            proxy_url: k.proxy_url.trim().into(),
            attrs,
            meta,
        };
        let origin = Some(KeyLocation {
            family: "vertex",
            group: d.origin.0,
            key: d.origin.1,
        });
        out.push((d.finish(Some(&k.excluded), &k.models, &k.raw_models), origin));
    }
}
