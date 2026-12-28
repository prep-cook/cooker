//! Credentials read from credential files.

use super::*;

/// Moves each key that account files of other tools spell with hyphens to its canonical
/// name ([`canonical_metadata_key`](crate::credential::canonical_metadata_key)), unless that
/// is set. Whatever reads credential metadata gets it through here.
pub fn normalize_metadata(meta: &mut Map<String, Json>) {
    use crate::credential::canonical_metadata_key;
    let hyphenated: Vec<String> = meta
        .keys()
        .filter(|key| canonical_metadata_key(key) != key.as_str())
        .cloned()
        .collect();
    for key in hyphenated {
        if let Some(value) = meta.remove(&key) {
            meta.entry(canonical_metadata_key(&key)).or_insert(value);
        }
    }
}

/// [`normalize_metadata`] on a document whose numbers keep their text.
pub fn normalize_document(doc: &mut BTreeMap<String, crate::json::GoValue>) {
    use crate::credential::canonical_metadata_key;
    let hyphenated: Vec<String> = doc
        .keys()
        .filter(|key| canonical_metadata_key(key) != key.as_str())
        .cloned()
        .collect();
    for key in hyphenated {
        if let Some(value) = doc.remove(&key) {
            doc.entry(canonical_metadata_key(&key).to_owned()).or_insert(value);
        }
    }
}

/// Go `credentialweight.ParseValue` for JSON metadata.
pub fn parse_weight(value: &Json) -> Result<i64, String> {
    let normalize = |w: i64| {
        if w <= 0 {
            Ok(0)
        } else if w > WEIGHT_MAX {
            Err(format!("weight must not exceed {WEIGHT_MAX}"))
        } else {
            Ok(w)
        }
    };
    match value {
        Json::Number(n) => {
            let f = n.as_f64().unwrap_or(f64::NAN);
            if !f.is_finite() || f.trunc() != f {
                Err("weight must be an integer".into())
            } else if f <= 0.0 {
                Ok(0)
            } else if f > WEIGHT_MAX as f64 {
                Err(format!("weight must not exceed {WEIGHT_MAX}"))
            } else {
                Ok(f as i64)
            }
        }
        Json::String(s) if s.trim().is_empty() => Ok(1),
        Json::String(s) => s
            .trim()
            .parse::<i64>()
            .map_err(|e| format!("weight must be an integer: {e}"))
            .and_then(normalize),
        _ => Err("weight must be an integer".into()),
    }
}

/// Loads a credential from file bytes and warns about rejected error rules.
/// Invalid JSON and unclaimed providers return `Ok(None)`.
pub fn from_file(auth_dir: &Path, path: &Path, data: &[u8]) -> Result<Option<Credential>, String> {
    let Ok(meta) = serde_json::from_slice::<Map<String, Json>>(data) else {
        return Ok(None);
    };
    let credential = from_document(auth_dir, path, meta)?;
    if let Some(credential) = &credential {
        crate::candidate::warn_on_invalid_rules(credential);
    }
    Ok(credential)
}

/// Synthesizes a credential from a decoded document without emitting load warnings.
pub fn from_document(auth_dir: &Path, path: &Path, mut meta: Map<String, Json>) -> Result<Option<Credential>, String> {
    normalize_metadata(&mut meta);
    let weight = match meta.get("weight") {
        Some(w) => Some(parse_weight(w).map_err(|e| format!("invalid metadata weight: {e}"))?),
        None => None,
    };
    let provider = meta
        .get("type")
        .and_then(Json::as_str)
        .unwrap_or_default()
        .trim()
        .go_lower();
    if provider.is_empty() || provider == "gemini" || provider == "gemini-cli" {
        return Ok(None);
    }
    if provider == "claude"
        && let Some(zone) = meta.get("timezone")
    {
        let name = zone.as_str().ok_or("Claude timezone must be a string")?;
        ck_config::claude_timezone(name).map_err(|e| e.to_string())?;
    }
    let mut attrs = file_attributes(path, &meta, weight);
    if matches!(provider.as_str(), "kimi" | "kimi-ai" | "kimi.ai" | "kimi.com") {
        kimi_attributes(&provider, &meta, &mut attrs);
    }
    if provider == "codex" {
        let plan = meta
            .get("plan_type")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                let token = meta.get("id_token").and_then(Json::as_str)?.trim();
                (!token.is_empty()).then(|| codex_plan(token))
            });
        if let Some(plan) = plan {
            attrs.insert("plan_type".into(), plan);
        }
    }
    // Always present for files, even empty: routing must not fall back to a raw
    // metadata prefix that Go's normalization rejected (for example "a/b").
    let prefix = meta.get("prefix").and_then(Json::as_str).map(normalize_prefix);
    attrs.insert("prefix".into(), prefix.unwrap_or_default());
    if let Some(proxy) = meta.get("proxy_url").and_then(Json::as_str)
        && !proxy.is_empty()
    {
        attrs.insert("proxy_url".into(), proxy.into());
    }
    let id = path
        .strip_prefix(auth_dir)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned();
    let mut cred = Credential {
        id,
        provider,
        source: Source::File(path.to_owned()),
        disabled: false,
        label: String::new(),
        attributes: attrs,
        metadata: meta,
        group_prices: None,
        revision: 0,
    };
    cred.refresh_derived();
    Ok(Some(cred))
}

fn file_attributes(path: &Path, meta: &Map<String, Json>, weight: Option<i64>) -> BTreeMap<String, String> {
    let full = path.display().to_string();
    let mut attrs = BTreeMap::new();
    for key in ["source", "path"] {
        attrs.insert(key.into(), full.clone());
    }
    attrs.insert("source_backend".into(), "file".into());
    match meta.get("priority") {
        Some(Json::Number(n)) => {
            let p = n.as_f64().map(|f| f.trunc() as i64).unwrap_or(0);
            attrs.insert("priority".into(), p.to_string());
            attrs.insert("file_priority".into(), "true".into());
        }
        Some(Json::String(s)) if s.trim().parse::<i64>().is_ok() => {
            attrs.insert("priority".into(), s.trim().into());
            attrs.insert("file_priority".into(), "true".into());
        }
        _ => {}
    }
    if let Some(w) = weight {
        attrs.insert("weight".into(), w.to_string());
    }
    if let Some(note) = meta.get("note").and_then(Json::as_str).map(str::trim)
        && !note.is_empty()
    {
        attrs.insert("note".into(), note.into());
    }
    if let Some(Json::Object(h)) = meta.get("headers") {
        for (k, v) in h {
            if let (k, Some(v)) = (k.trim(), v.as_str().map(str::trim))
                && !k.is_empty()
                && !v.is_empty()
            {
                attrs.insert(format!("header:{k}"), v.into());
            }
        }
    }
    if let Some(aliases) = oauth_aliases(meta) {
        attrs.insert("model_aliases".into(), aliases);
    }
    if let Some(names) = openapi_models(meta) {
        attrs.insert("openapi_models".into(), names);
    }
    // Invalid rules must not drop the credential: keep the valid entries and warn (Go
    // 1a28c61e). Only the credential's own rules are stored; the global
    // `oauth-excluded-models` apply at registration when there are none (Go b015f208).
    let (per_account, invalid) = excluded_models_from_metadata(meta);
    if let Some(error) = invalid {
        let file = path.file_name().unwrap_or_default().to_string_lossy();
        tracing::warn!(%error, "ignoring invalid excluded models in auth file {file}");
    }
    let combined = excluded_union(&[&per_account]);
    if !combined.is_empty() {
        attrs.insert("excluded_models".into(), combined.join(","));
    }
    attrs.insert("auth_kind".into(), "oauth".into());
    if let Some(p) = meta
        .get("fingerprint_profile")
        .and_then(Json::as_str)
        .map(|s| s.trim().go_lower())
        && !p.is_empty()
    {
        attrs.insert("fingerprint_profile".into(), p);
    }
    attrs
}

/// Go `buildAuthFromFileData`'s fallback for an uploaded file no synthesizer claims:
/// provider is the raw `type` (or `unknown`), label the email or provider, and only
/// `path`, `source` and custom headers as attributes. Go keeps it registered until
/// restart; the caller decides how long it lives. `None` for invalid JSON.
pub fn upload_fallback(auth_dir: &Path, path: &Path, data: &[u8]) -> Option<Credential> {
    let mut meta = serde_json::from_slice::<Map<String, Json>>(data).ok()?;
    normalize_metadata(&mut meta);
    let provider = match meta.get("type").and_then(Json::as_str) {
        Some(t) if !t.is_empty() => t.to_owned(),
        _ => "unknown".to_owned(),
    };
    let label = match meta.get("email").and_then(Json::as_str) {
        Some(e) if !e.is_empty() => e.to_owned(),
        _ => provider.clone(),
    };
    let full = path.display().to_string();
    let mut attributes = BTreeMap::from([("path".to_owned(), full.clone()), ("source".to_owned(), full)]);
    if let Some(Json::Object(h)) = meta.get("headers") {
        for (k, v) in h {
            if let (k, Some(v)) = (k.trim(), v.as_str().map(str::trim))
                && !k.is_empty()
                && !v.is_empty()
            {
                attributes.insert(format!("header:{k}"), v.into());
            }
        }
    }
    // Go `authIDForPath`: relative to the absolute auth dir (lexical, no symlinks).
    let absolute = |p: &Path| std::path::absolute(p).unwrap_or_else(|_| p.to_owned());
    let (dir, file) = (absolute(auth_dir), absolute(path));
    let credential = Credential {
        id: file.strip_prefix(&dir).unwrap_or(&file).to_string_lossy().into_owned(),
        provider,
        source: Source::File(path.to_owned()),
        disabled: meta.get("disabled").and_then(Json::as_bool).unwrap_or(false),
        label,
        attributes,
        metadata: meta,
        group_prices: None,
        revision: 0,
    };
    crate::candidate::warn_on_invalid_rules(&credential);
    Some(credential)
}

#[test]
fn claude_timezone_is_checked_when_loading_credentials() {
    let cfg = Config::default();
    let bad = br#"{"type":" Claude ","timezone":"Asia/Tokoyo"}"#;
    let valid = br#"{"type":"claude","timezone":"Asia/Tokyo"}"#;
    let other = br#"{"type":"codex","timezone":"other"}"#;
    let error = from_file(&cfg.auth_dir, Path::new("bad.json"), bad).unwrap_err();
    assert!(error.contains("timezone") && !error.contains("Tokoyo"));
    let non_string = br#"{"type":"claude","timezone":12}"#;
    assert!(
        from_file(&cfg.auth_dir, Path::new("bad.json"), non_string)
            .unwrap_err()
            .contains("timezone")
    );
    let documents = [
        (cfg.auth_dir.join("bad.json"), bad.to_vec()),
        (cfg.auth_dir.join("valid.json"), valid.to_vec()),
        (cfg.auth_dir.join("other.json"), other.to_vec()),
    ];
    let scan = scan_documents(&cfg, documents);
    let ids: Vec<_> = scan.credentials.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids, ["other.json", "valid.json"]);
}
