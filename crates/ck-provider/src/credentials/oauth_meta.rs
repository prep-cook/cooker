//! Aliases, exclusions and attributes of OAuth accounts.

use super::*;

/// Go `extractOAuthModelAliasesFromMetadata`: the entries of `model_aliases`, then
/// (d9451cb6) of `models`, sanitized as one list, as the `model_aliases` attribute.
pub(super) fn oauth_aliases(meta: &Map<String, Json>) -> Option<String> {
    let entries: Vec<Map<String, Json>> = ["model_aliases", "models"]
        .into_iter()
        .filter_map(|key| go_alias_entries(meta.get(key)?))
        .flatten()
        .collect();
    let mut seen = HashSet::new();
    let clean: Vec<Json> = entries
        .iter()
        .filter_map(|e| {
            let name = e.get("name")?.as_str()?.trim();
            let alias = e.get("alias")?.as_str()?.trim();
            (!name.is_empty() && !alias.is_empty() && !name.go_eq_fold(alias)).then_some((name, alias, e))
        })
        .filter(|(_, alias, _)| seen.insert(alias.go_lower()))
        .map(|(name, alias, e)| {
            let mut out = Map::new();
            out.insert("name".into(), name.into());
            out.insert("alias".into(), alias.into());
            if e.get("fork").and_then(Json::as_bool) == Some(true) {
                out.insert("fork".into(), true.into());
            }
            if let Some(d) = e.get("display-name").and_then(Json::as_str).map(str::trim)
                && !d.is_empty()
            {
                out.insert("display-name".into(), d.into());
            }
            if e.get("force-mapping").and_then(Json::as_bool) == Some(true) {
                out.insert("force-mapping".into(), true.into());
            }
            Json::Object(out)
        })
        .collect();
    (!clean.is_empty()).then(|| Json::Array(clean).to_string())
}

/// `json.Unmarshal` into `[]config.OAuthModelAlias`: each entry's fields under their
/// tag names, or nothing
/// when any element does not decode (a string, or a field of the wrong type), since Go
/// drops the whole list on the error.
fn go_alias_entries(raw: &Json) -> Option<Vec<Map<String, Json>>> {
    type IsKind = fn(&Json) -> bool;
    const FIELDS: [(&str, IsKind); 5] = [
        ("name", Json::is_string),
        ("alias", Json::is_string),
        ("display-name", Json::is_string),
        ("fork", Json::is_boolean),
        ("force-mapping", Json::is_boolean),
    ];
    let mut out = Vec::new();
    for item in raw.as_array()? {
        let entry = match item {
            Json::Null => continue,
            Json::Object(entry) => entry,
            _ => return None,
        };
        // Go re-marshals the metadata map (keys sorted) before decoding it, and decoding
        // matches keys case-insensitively, the last match winning.
        let mut keys: Vec<(&String, &Json)> = entry.iter().collect();
        keys.sort_unstable_by(|a, b| a.0.cmp(b.0));
        let mut fields = Map::new();
        for (key, value) in keys {
            let Some((field, ok)) = FIELDS.iter().find(|(f, _)| key.go_eq_fold(f)) else {
                continue;
            };
            if value.is_null() {
                continue;
            }
            if !ok(value) {
                return None;
            }
            fields.insert((*field).to_owned(), value.clone());
        }
        out.push(fields);
    }
    Some(out)
}

/// Go `applyOpenAPIModelsAttribute` (d9451cb6): the `openapi_models` and `models`
/// names (a comma list, strings, or entries' `name`), first spelling of each kept.
pub(super) fn openapi_models(meta: &Map<String, Json>) -> Option<String> {
    let mut seen = HashSet::new();
    let mut names = Vec::new();
    for raw in ["openapi_models", "models"].into_iter().filter_map(|key| meta.get(key)) {
        crate::registry::dynamic::for_each_model_name(raw, |name| {
            let name = name.trim();
            if !name.is_empty() && seen.insert(name.go_lower()) {
                names.push(name.to_owned());
            }
        });
    }
    (!names.is_empty()).then(|| names.join(","))
}

/// Go `codex.ParseJWTToken(...).GetPlanType()`, defaulting to "free".
const KIMI_COM: &str = "kimi.com";

const KIMI_AI: &str = "kimi.ai";

/// Go `FileSynthesizer`'s Kimi branch: keep `domain` and `base_url`, canonicalize
/// the domain and default the API base URL from the resolved domain.
pub(super) fn kimi_attributes(provider: &str, meta: &Map<String, Json>, attrs: &mut BTreeMap<String, String>) {
    let text = |key: &str| {
        meta.get(key)
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let (domain, base_url) = (text("domain"), text("base_url"));
    // Go `ResolveKimiDomainFromAuth`. Its metadata steps repeat the attribute
    // steps, `type` equals the provider, and every provider that reaches this
    // branch classifies, so the file-name fallback is unreachable.
    let resolved = domain
        .and_then(kimi_domain)
        .or_else(|| base_url.and_then(kimi_url_domain))
        .or_else(|| kimi_domain(provider))
        .unwrap_or(KIMI_COM);
    let normalized = domain.map_or(resolved, |d| {
        kimi_domain(d).filter(|d| *d == KIMI_AI).unwrap_or(KIMI_COM)
    });
    attrs.insert("domain".into(), normalized.into());
    let default_base = if resolved == KIMI_AI {
        "https://api.kimi.ai/coding"
    } else {
        "https://api.kimi.com/coding"
    };
    attrs.insert("base_url".into(), base_url.unwrap_or(default_base).into());
}

/// Go `IsKimiAIDomain` / `IsKimiComDomain`.
fn kimi_domain(s: &str) -> Option<&'static str> {
    let d = s.trim().go_lower();
    if matches!(d.as_str(), "kimi.ai" | "ai" | "kimi-ai") || d.ends_with(".kimi.ai") {
        Some(KIMI_AI)
    } else if matches!(d.as_str(), "kimi.com" | "com" | "kimi") || d.ends_with(".kimi.com") {
        Some(KIMI_COM)
    } else {
        None
    }
}

/// Go `isKimiAIHost` / `isKimiComHost`: a URL Go cannot parse classifies as neither.
fn kimi_url_domain(raw: &str) -> Option<&'static str> {
    let host = ck_config::go_url::parse(raw.trim())?.hostname().trim().go_lower();
    if host == KIMI_AI || host.ends_with(".kimi.ai") {
        Some(KIMI_AI)
    } else if host == KIMI_COM || host.ends_with(".kimi.com") {
        Some(KIMI_COM)
    } else {
        None
    }
}

pub(super) fn codex_plan(token: &str) -> String {
    use base64::Engine;
    let payload = token.split('.').collect::<Vec<_>>();
    payload
        .get(1)
        .filter(|_| payload.len() == 3)
        .and_then(|p| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(p.trim_end_matches('='))
                .ok()
        })
        .and_then(|bytes| serde_json::from_slice::<Json>(&bytes).ok())
        .and_then(|claims| {
            Some(
                claims
                    .get("https://api.openai.com/auth")?
                    .get("chatgpt_plan_type")?
                    .as_str()?
                    .trim()
                    .to_owned(),
            )
        })
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "free".into())
}

/// Go `NormalizeOAuthExcludedModels` over `oauth.excluded-models`.
pub fn oauth_excluded(cfg: &Config) -> HashMap<String, Vec<String>> {
    let mut out = HashMap::new();
    if let Some(map) = cfg
        .document
        .get("oauth")
        .and_then(|o| o.get("excluded-models"))
        .and_then(Value::as_mapping)
    {
        for (provider, models) in map {
            let provider = text(Some(provider)).trim().go_lower();
            let models = normalize_excluded(&strings(Some(models)));
            if !provider.is_empty() && !models.is_empty() {
                out.insert(provider, models);
            }
        }
    }
    out
}
