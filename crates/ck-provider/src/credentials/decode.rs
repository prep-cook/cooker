//! Decoding and sanitizing the configured key groups.

use super::*;

const SHARED: &[&str] = &[
    "priority",
    "prefix",
    "proxy-url",
    "headers",
    "models",
    "excluded-models",
    "disable-cooling",
    "request-retry",
    "request-scoped-errors",
];

pub(super) fn groups<'a>(cfg: &'a Config, family: &str) -> &'a [Value] {
    cfg.api_key_groups(family)
}

/// The base address of `family` as cooker needs it: a pasted endpoint loses the path that
/// cooker adds to each request itself. Any other path belongs to a proxy and stays.
pub(crate) fn normalize_base_url(family: &str, base: &str) -> String {
    let base = base.trim();
    let path = base.trim_end_matches('/');
    let endings: &[&str] = match family {
        "claude" => &["/v1/messages", "/v1"],
        "codex" | "xai" | "meta" | "openai-compatibility" => &[
            "/chat/completions",
            "/responses",
            "/images/generations",
            "/embeddings",
            "/models",
        ],
        "gemini" | "interactions" => &["/v1beta/interactions", "/v1beta/models", "/v1beta"],
        _ => &[],
    };
    let gemini_model = || {
        let (prefix, _) = path.rsplit_once("/v1beta/models/")?;
        endings.contains(&"/v1beta").then_some(prefix)
    };
    endings
        .iter()
        .find_map(|ending| path.strip_suffix(ending))
        .or_else(gemini_model)
        // A host of that name is no path.
        .filter(|prefix| !prefix.ends_with(":/"))
        .map_or(base, |prefix| prefix.trim_end_matches('/'))
        .to_owned()
}

/// `expandV8Groups`: a key inherits the group's base-url and shared fields; a key's
/// own non-null value wins.
fn expand(cfg: &Config, family: &str) -> Vec<((usize, usize), serde_yaml_ng::Mapping)> {
    let mut out = Vec::new();
    for (g, group) in groups(cfg, family).iter().enumerate() {
        let Some(group) = group.as_mapping() else { continue };
        // A switched-off group has no keys; `g` stays its place in the document.
        if boolean(group.get("disabled")).unwrap_or(false) {
            continue;
        }
        for (k, key) in group
            .get("keys")
            .and_then(Value::as_sequence)
            .into_iter()
            .flatten()
            .enumerate()
        {
            let mut item = serde_yaml_ng::Mapping::new();
            for (field, value) in group {
                let name = field.as_str().unwrap_or_default();
                if name == "base-url" || SHARED.contains(&name) {
                    item.insert(field.clone(), value.clone());
                }
            }
            for (field, value) in key.as_mapping().into_iter().flatten() {
                if !value.is_null() {
                    item.insert(field.clone(), value.clone());
                }
            }
            out.push(((g, k), item));
        }
    }
    out
}

pub(super) fn decode(family: &str, item: &serde_yaml_ng::Mapping) -> Key {
    let get = |k: &str| item.get(k);
    Key {
        index: 0,
        origin: (0, 0),
        api_key: text(get("api-key")),
        base_url: normalize_base_url(family, &text(get("base-url"))),
        priority: int(get("priority")).unwrap_or(0),
        weight: int(get("weight")),
        prefix: text(get("prefix")),
        proxy_url: text(get("proxy-url")),
        headers: headers(get("headers")),
        excluded: strings(get("excluded-models")),
        disable_cooling: boolean(get("disable-cooling")),
        request_retry: int(get("request-retry")),
        rules: get("request-scoped-errors")
            .and_then(Value::as_sequence)
            .cloned()
            .unwrap_or_default(),
        models: get("models")
            .and_then(Value::as_sequence)
            .into_iter()
            .flatten()
            .map(|m| (text(m.get("name")), text(m.get("alias"))))
            .collect(),
        raw_models: raw_models(get("models")),
        websockets: boolean(get("websockets")).unwrap_or(false),
        alpha_search: boolean(get("alpha-search")).unwrap_or(false),
        disable_codex_cloaking: boolean(get("disable-codex-cloaking")),
        rebuild_mid_system_message: boolean(get("rebuild-mid-system-message")).unwrap_or(false),
        native_tool_search: boolean(get("native-tool-search")).unwrap_or(false),
        fingerprint_profile: text(get("fingerprint-profile")),
    }
}

/// Family sanitizers from `LoadConfig`, returning keys with their runtime index.
pub(super) fn sanitized(cfg: &Config, family: &str) -> Vec<Key> {
    let mut keys: Vec<Key> = expand(cfg, family)
        .iter()
        .map(|(origin, item)| Key {
            origin: *origin,
            ..decode(family, item)
        })
        .collect();
    let mut seen = HashSet::new();
    keys.retain_mut(|k| match family {
        "gemini" | "interactions" => {
            k.api_key = k.api_key.trim().to_owned();
            k.base_url = k.base_url.trim().to_owned();
            if k.api_key.is_empty() && k.base_url.is_empty() {
                return false;
            }
            k.prefix = normalize_prefix(&k.prefix);
            k.proxy_url = k.proxy_url.trim().to_owned();
            k.excluded = normalize_excluded(&k.excluded);
            let id = [
                k.api_key.as_str(),
                &k.base_url,
                &k.proxy_url,
                &k.prefix,
                &sorted_headers(&k.headers),
            ]
            .join("\0");
            seen.insert(id)
        }
        "vertex" => {
            k.api_key = k.api_key.trim().to_owned();
            if k.api_key.is_empty() {
                return false;
            }
            k.prefix = normalize_prefix(&k.prefix);
            k.base_url = k.base_url.trim().to_owned();
            k.proxy_url = k.proxy_url.trim().to_owned();
            k.excluded = normalize_excluded(&k.excluded);
            // SanitizeVertexCompatKeys drops models without a name; since v8.0.35
            // (d9451cb6) a model without an alias stays and registers under its name.
            k.models = std::mem::take(&mut k.models)
                .into_iter()
                .map(|(n, a)| (n.trim().to_owned(), a.trim().to_owned()))
                .filter(|(n, _)| !n.is_empty())
                .collect();
            k.raw_models.retain(|m| {
                m.get("name")
                    .and_then(Json::as_str)
                    .is_some_and(|v| !v.trim().is_empty())
            });
            seen.insert(format!("{}|{}", k.api_key, k.base_url))
        }
        "codex" | "xai" => {
            k.prefix = normalize_prefix(&k.prefix);
            k.base_url = k.base_url.trim().to_owned();
            k.excluded = normalize_excluded(&k.excluded);
            if family == "xai" {
                k.alpha_search = false;
            }
            !k.base_url.is_empty()
        }
        "meta" => {
            k.api_key = k.api_key.trim().to_owned();
            if k.api_key.is_empty() || k.api_key.starts_with("dca:") {
                return false;
            }
            k.prefix = normalize_prefix(&k.prefix);
            k.base_url = k.base_url.trim().to_owned();
            if k.base_url.is_empty() {
                k.base_url = "https://api.meta.ai/v1".into();
            }
            k.excluded = normalize_excluded(&k.excluded);
            k.alpha_search = false;
            true
        }
        _ => {
            // claude
            k.prefix = normalize_prefix(&k.prefix);
            k.excluded = normalize_excluded(&k.excluded);
            true
        }
    });
    for (i, k) in keys.iter_mut().enumerate() {
        k.index = i;
    }
    keys
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_named_like_an_endpoint_stays() {
        assert_eq!(normalize_base_url("codex", "http://models"), "http://models");
    }

    #[test]
    fn configured_base_urls_lose_only_the_path_cooker_adds() {
        const OPENAI: &[(&str, &str)] = &[
            ("/relay/v1/chat/completions", "/relay/v1"),
            ("/relay/v2/responses/", "/relay/v2"),
            ("/v1/images/generations", "/v1"),
            ("/v1/embeddings", "/v1"),
            ("/v1/models", "/v1"),
            ("/v1/", "/v1/"),
            ("/relay/v1/messages", "/relay/v1/messages"),
            ("/v1/responses/archive", "/v1/responses/archive"),
            ("/v1?key=a/b", "/v1?key=a/b"),
        ];
        const GEMINI: &[(&str, &str)] = &[
            ("/relay/v1beta", "/relay"),
            ("/v1beta/models", ""),
            ("/v1beta/interactions", ""),
            ("/relay/v1beta/models/gemini:generateContent", "/relay"),
            ("/relay/v1beta/models-proxy", "/relay/v1beta/models-proxy"),
        ];
        const CLAUDE: &[(&str, &str)] = &[
            ("/v1/messages", ""),
            ("/anthropic/v1/messages/", "/anthropic"),
            ("/anthropic/v1", "/anthropic"),
            ("/anthropic", "/anthropic"),
            ("/v2/messages", "/v2/messages"),
        ];
        for (family, paths) in [
            ("claude", CLAUDE),
            ("codex", OPENAI),
            ("xai", OPENAI),
            ("meta", OPENAI),
            ("openai-compatibility", OPENAI),
            ("gemini", GEMINI),
            ("interactions", GEMINI),
            ("vertex", &[("/v1/endpoints/openapi", "/v1/endpoints/openapi")]),
        ] {
            for (path, clean) in paths {
                let origin = "https://user:pass@fixture.invalid:443";
                let cfg = Config::parse(&format!(
                    "api-keys: {{{family}: [{{base-url: '{origin}{path}', keys: [{{api-key: test-key}}]}}]}}"
                ))
                .unwrap();
                let credential = from_config(&cfg).pop().unwrap();
                assert_eq!(
                    credential.attributes["base_url"],
                    format!("{origin}{clean}"),
                    "{family} {path}"
                );
            }
        }
    }
}
