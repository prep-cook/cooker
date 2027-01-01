//! Checking, decoding and refreshing the catalog.

use super::*;

/// `staticModelsJSON`'s sections.
const SECTIONS: [&str; 13] = [
    "claude",
    "gemini",
    "vertex",
    "aistudio",
    "codex-free",
    "codex-team",
    "codex-plus",
    "codex-pro",
    "kimi",
    "antigravity",
    "xai",
    "devin",
    "meta",
];

/// An object's members in order, repeats included, each value as its JSON text.
struct Members<'a>(pub(super) Vec<(String, &'a serde_json::value::RawValue)>);

impl<'de> Deserialize<'de> for Members<'de> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Visit;
        impl<'de> serde::de::Visitor<'de> for Visit {
            type Value = Members<'de>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut out = Vec::new();
                while let Some(member) = map.next_entry()? {
                    out.push(member);
                }
                Ok(Members(out))
            }
        }
        d.deserialize_map(Visit)
    }
}

/// Where Go's typed decode of a catalog would differ from the decoded `Map` the refresh
/// keeps: a known section or field named in another case (Go matches it case-insensitively)
/// or repeated (Go decodes each occurrence in turn into the same field), and an integer
/// field holding anything but an integer literal (serde reads `-0.0` and `1e-400` as zero).
pub(super) fn check_catalog_members(json: &str) -> Result<(), String> {
    use crate::gostr::GoStr;
    use serde_json::value::RawValue;
    fn known<'a>(names: &[&'static str], obj: &Members<'a>, at: &str) -> Result<Vec<(usize, &'a RawValue)>, String> {
        let mut seen = vec![false; names.len()];
        let mut out = Vec::new();
        for (key, v) in &obj.0 {
            let Some(i) = names.iter().position(|n| n.go_eq_fold(key)) else {
                continue;
            };
            if key != names[i] {
                return Err(format!("{at}: member {key:?} is {:?} in another case", names[i]));
            }
            if std::mem::replace(&mut seen[i], true) {
                return Err(format!("{at}: member {key:?} is repeated"));
            }
            out.push((i, *v));
        }
        Ok(out)
    }
    fn object(v: &RawValue) -> Option<Result<Members<'_>, String>> {
        v.get()
            .starts_with('{')
            .then(|| serde_json::from_str(v.get()).map_err(|e| e.to_string()))
    }
    fn integer(v: &RawValue) -> bool {
        let text = v.get();
        let digits = text.strip_prefix('-').unwrap_or(text);
        text == "null"
            || (!digits.is_empty()
                && digits.bytes().all(|b| b.is_ascii_digit())
                && (digits == "0" || !digits.starts_with('0')))
    }
    fn fields(table: &[(&'static str, Kind, bool)], obj: &Members, at: &str) -> Result<(), String> {
        let names: Vec<&'static str> = table.iter().map(|f| f.0).collect();
        for (i, v) in known(&names, obj, at)? {
            let (name, kind, _) = table[i];
            let at = format!("{at}.{name}");
            match kind {
                Int if !integer(v) => return Err(format!("{at}: {} is not an integer", v.get())),
                Thinking => {
                    if let Some(t) = object(v) {
                        fields(&THINKING, &t?, &at)?;
                    }
                }
                Config => {
                    if let Some(c) = object(v) {
                        for (_, headers) in known(&["override_header"], &c?, &at)? {
                            // Go records a type error even when a repeated key's later value
                            // would replace it; header names are matched as written.
                            let Some(headers) = object(headers) else { continue };
                            for (name, value) in headers?.0 {
                                if !(value.get().starts_with('"') || value.get() == "null") {
                                    return Err(format!(
                                        "{at}.override_header.{name}: {} is not a string",
                                        value.get()
                                    ));
                                }
                            }
                        }
                    }
                }
                Native => {
                    if let Some(n) = object(v) {
                        known(&["web_search", "tool_search"], &n?, &at)?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
    let root: Members = serde_json::from_str(json).map_err(|e| e.to_string())?;
    for (i, models) in known(&SECTIONS, &root, "catalog")? {
        let section = SECTIONS[i];
        let Ok(models) = serde_json::from_str::<Vec<&RawValue>>(models.get()) else {
            continue;
        };
        for (n, model) in models.into_iter().enumerate() {
            if let Some(model) = object(model) {
                fields(&MODEL, &model?, &format!("{section}[{n}]"))?;
            }
        }
    }
    Ok(())
}

/// Go `json.Unmarshal` into `staticModelsJSON`: every model of its sections decodes.
pub(super) fn decode_catalog(root: &Map<String, Value>) -> Result<(), String> {
    for section in SECTIONS {
        match root.get(section) {
            None | Some(Value::Null) => {}
            Some(Value::Array(models)) => {
                for model in models {
                    match model {
                        Value::Null => {}
                        Value::Object(m) => {
                            go_model_json(m).map_err(|e| format!("decode models catalog: {section}: {e}"))?;
                        }
                        other => return Err(format!("decode models catalog: {section}: cannot unmarshal {other}")),
                    }
                }
            }
            Some(other) => return Err(format!("decode models catalog: {section}: cannot unmarshal {other}")),
        }
    }
    Ok(())
}

/// Dated and bracketed Claude variants (`claude-sonnet-5-5-20261001`,
/// `claude-opus-5-5[1m]`) share their catalog entry's capabilities (Go
/// `claudeFamilyModelIDs`): the ID without a `[...]` suffix, then also without a
/// `-YYYYMMDD` date.
pub(crate) fn claude_family_ids(id: &str) -> Vec<&str> {
    let mut candidates = Vec::new();
    if !id.starts_with("claude-") {
        return candidates;
    }
    let mut base = id;
    if let Some(i) = base.find('[').filter(|&i| i > 0 && base.ends_with(']')) {
        base = &base[..i];
        candidates.push(base);
    }
    let n = base.len();
    if n > 9 && base.as_bytes()[n - 9] == b'-' && base.as_bytes()[n - 8..].iter().all(u8::is_ascii_digit) {
        candidates.push(&base[..n - 9]);
    }
    candidates
}

/// The static catalog in effect (Go `getModels()`): the embedded models.json until a
/// remote refresh ([`refresh_catalog`]) replaces it.
pub fn pinned() -> &'static Catalog {
    static EMBEDDED: LazyLock<Catalog> =
        LazyLock::new(|| Catalog::parse(MODELS_JSON).expect("embedded models.json is valid"));
    CURRENT
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .unwrap_or(&EMBEDDED)
}

/// The refreshed catalog, once one replaced the embedded copy.
// ponytail: `pinned()` hands out `'static` borrows, so a replaced catalog is kept alive
// (leaked) rather than freed: about half a megabyte per upstream catalog change, which
// happens a few times a month. Switch callers to an `Arc` snapshot to reclaim it.
static CURRENT: std::sync::RwLock<Option<&'static Catalog>> = std::sync::RwLock::new(None);

pub(super) static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Bumped whenever [`refresh_catalog`] swaps in a different catalog; caches derived from
/// [`pinned`] key on it.
pub fn catalog_generation() -> u64 {
    GENERATION.load(std::sync::atomic::Ordering::Acquire)
}

/// Go `validateModelsCatalog`: in the required sections every model is an object with a
/// non-empty, unique (trimmed) `id`. Empty or missing sections are allowed.
pub(super) fn validate_catalog(root: &Map<String, Value>) -> Result<(), String> {
    const REQUIRED: [&str; 12] = [
        "claude",
        "gemini",
        "vertex",
        "aistudio",
        "codex-free",
        "codex-team",
        "codex-plus",
        "codex-pro",
        "kimi",
        "antigravity",
        "xai",
        "meta",
    ];
    for section in REQUIRED {
        let models = match root.get(section) {
            None | Some(Value::Null) => continue,
            Some(Value::Array(models)) => models,
            Some(_) => return Err(format!("{section} is not a list")),
        };
        let mut seen = std::collections::HashSet::new();
        for (i, model) in models.iter().enumerate() {
            let Some(model) = model.as_object() else {
                return Err(format!("{section}[{i}] is null"));
            };
            // The ID Go's typed decode reads.
            let decoded = go_model_json(model).map_err(|e| format!("{section}[{i}]: {e}"))?;
            let id = decoded.get("id").and_then(Value::as_str).unwrap_or_default().trim();
            if id.is_empty() {
                return Err(format!("{section}[{i}] has empty id"));
            }
            if !seen.insert(id.to_owned()) {
                return Err(format!("{section} contains duplicate model id {id:?}"));
            }
        }
    }
    Ok(())
}

/// Go `detectChangedProviders`: the providers whose section differs. Gemini covers both
/// Gemini protocols and the Codex tiers are one provider.
pub(super) fn changed_providers(old: &Catalog, new: &Catalog) -> Vec<String> {
    const SECTIONS: [(&str, &str); 17] = [
        ("claude", "claude"),
        ("gemini", "gemini"),
        ("gemini-interactions", "gemini"),
        ("vertex", "vertex"),
        ("aistudio", "aistudio"),
        ("codex", "codex-free"),
        ("codex", "codex-team"),
        ("codex", "codex-plus"),
        ("codex", "codex-pro"),
        ("kimi", "kimi"),
        ("kimi-ai", "kimi"),
        ("kimi.ai", "kimi"),
        ("kimi.com", "kimi"),
        ("antigravity", "antigravity"),
        ("xai", "xai"),
        ("devin", "devin"),
        ("meta", "meta"),
    ];
    let mut changed: Vec<String> = Vec::new();
    for (provider, section) in SECTIONS {
        if changed.iter().any(|p| p == provider) {
            continue;
        }
        let raws = |c: &Catalog| c.channel(section).iter().map(|m| m.raw.clone()).collect::<Vec<_>>();
        if raws(old) != raws(new) {
            changed.push(provider.to_owned());
        }
    }
    changed
}

/// Go `validateCatalogBytes`: whether [`refresh_catalog`] would accept `json`.
pub fn validate_catalog_json(json: &str) -> Result<(), String> {
    checked_catalog(json).map(drop)
}

fn checked_catalog(json: &str) -> Result<Map<String, Value>, String> {
    let root: Map<String, Value> = serde_json::from_str(json).map_err(|e| e.to_string())?;
    check_catalog_members(json)?;
    decode_catalog(&root)?;
    validate_catalog(&root)?;
    Ok(root)
}

/// Go `tryRefreshModels` after a fetch: parses and validates a remote models.json,
/// keeps the current `meta` section when the remote one is empty, and swaps it in when
/// it differs. Returns the changed providers (Go's refresh callback argument).
///
/// Keep the bundled `copilot` presets: remote catalogs lack their endpoint defaults.
pub fn refresh_catalog(json: &str) -> Result<Vec<String>, String> {
    let mut root = checked_catalog(json)?;
    let old = pinned();
    let current = |name: &str| Value::Array(old.channel(name).iter().map(|m| Value::Object(m.raw.clone())).collect());
    if root.get("meta").and_then(Value::as_array).is_none_or(Vec::is_empty) && !old.channel("meta").is_empty() {
        root.insert("meta".into(), current("meta"));
    }
    root.insert("copilot".into(), current("copilot"));
    keep_transcription(&mut root, old);
    let new = Catalog::from_root(root).map_err(|e| e.to_string())?;
    let changed = changed_providers(old, &new);
    let same =
        old.channels.len() == new.channels.len()
            && old.channels.iter().zip(&new.channels).all(|((a, am), (b, bm))| {
                a == b && am.len() == bm.len() && am.iter().zip(bm).all(|(x, y)| x.raw == y.raw)
            });
    if !same {
        *CURRENT.write().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Box::leak(Box::new(new)));
        GENERATION.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }
    Ok(changed)
}

// The route must remain discoverable even when the refreshed catalog omits it.
fn keep_transcription(root: &mut Map<String, Value>, old: &Catalog) {
    let id = crate::xai_media::TRANSCRIPTION_MODEL;
    let Some(model) = old.channel("xai").iter().find(|model| model.id == id) else {
        return;
    };
    let models = root.entry("xai").or_insert(Value::Null);
    if models.is_null() {
        *models = Value::Array(Vec::new());
    }
    if let Some(models) = models.as_array_mut()
        && !models
            .iter()
            .any(|model| model["id"].as_str().is_some_and(|name| name.trim() == id))
    {
        models.push(Value::Object(model.raw.clone()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcription_survives_a_catalog_refresh_that_omits_it() {
        let old = Catalog::parse(MODELS_JSON).unwrap();
        let mut root = checked_catalog(r#"{"xai":[{"id":"grok-4.7"}]}"#).unwrap();
        keep_transcription(&mut root, &old);
        keep_transcription(&mut root, &old);
        assert_eq!(root["xai"].as_array().unwrap().len(), 2);
        assert_eq!(root["xai"][1]["id"], "grok-stt");
    }
}
